#![deny(unsafe_code)]
#![deny(missing_docs)]
// SPDX-License-Identifier: MPL-2.0
//! SGEG 私有存储子系统 syscall — functions 层安全代理
//!
//! ## 职责
//!
//! - 0 unsafe, 纯类型安全 + 参数验证
//! - sgeg 鉴权 (走 `privileged::sgeg::api::pwm`_*)
//! - 用户指针 + 容量验证 (走 `privileged::syscall::api`)
//! - 委托 `privileged::driver::block` 执行块设备实际操作
//!
//! ## 与 privileged 边界
//!
//! privileged 暴露的 `block_device_count/list/info/is_present/total_sectors`
//! 已封装块设备 (ATA / `NVMe` / AHCI / virtio-blk) 注册表, functions 走该公共 API.
//!
//! ## 不允许简化: 即使 sgeg 私有, 仍走 functions 业务 + 鉴权 + 校验三段式.

use crate::functions::fs::egfs::adapter::egfs_service::get_egfs;
use crate::functions::sgeg::storage::esp;
use crate::privileged::driver::block as blk;
use crate::privileged::sgeg;
use crate::privileged::syscall::Errno;
use crate::privileged::syscall::api;

/// sgeg disk 域 = 4 (PWM domain 4 = storage 域)
const PWM_DOMAIN_STORAGE: u16 = 4;

/// 块设备信息写回结构 (4 个 `u32` + `[u8; 64]`, 共 80 字节; 与用户态 `src/user/lib/src/sys/mod.rs` 的同名结构一致)
#[repr(C)]
#[derive(Copy, Clone)]
pub struct UserDiskInfo {
    /// 块设备 ID
    pub disk_id: u32,
    /// 设备是否在位 (0/1)
    pub present: u32,
    /// 设备总扇区数
    pub total_sectors: u32,
    /// 写回的用户缓冲可容纳扇区数
    pub sectors: u32,
    /// 设备型号字符串 (定长 64 字节, 未占满填 0)
    pub model: [u8; 64],
}

const USER_DISK_INFO_SIZE: u64 = 80;

/// 列出已注册块设备 id. `disks` 为用户态 u64 数组, `max_count` 为容量.
/// 返回写入的设备数 (>= 0), 失败返 Errno.
///
/// # Errors
/// 当 `disks_ptr` 无效或用户缓冲区校验失败时返回 `Errno::Efault`;
/// 当 `max_count` 为 0 或字节数计算溢出时返回 `Errno::Einval`.
pub fn disk_list(disks_ptr: u64, max_count: u32) -> Result<usize, Errno> {
    if disks_ptr == 0 {
        return Err(Errno::Efault);
    }
    if max_count == 0 {
        return Err(Errno::Einval);
    }
    let bytes = u64::from(max_count).checked_mul(8).ok_or(Errno::Einval)?;
    if !api::validate_user_buf(disks_ptr, bytes) {
        return Err(Errno::Efault);
    }
    // 设备 ID 是 EGDF 全局设备表下标，块设备与输入/网络等设备共享同一张表，
    // 因此必须使用真实下标（block_device_list 的第一元组项），不能把块设备
    // 压缩编号 0..count 当作 ID。
    let devices = blk::block_device_list();
    let limit = (max_count as usize).min(devices.len());
    for (slot, (device_index, _, _)) in devices.iter().take(limit).enumerate() {
        if !api::write_u64_to_user(
            disks_ptr + (slot as u64) * 8,
            u64::try_from(*device_index).unwrap_or(u64::MAX),
        ) {
            return Err(Errno::Efault);
        }
    }
    Ok(limit)
}

/// 读单块设备信息. `info` 为 `UserDiskInfo` 用户指针 (80 字节, 与结构体尺寸一致).
///
/// # Errors
/// 当 `info_ptr` 无效或用户缓冲区校验失败时返回 `Errno::Efault`;
/// 当 `disk_id` 超出 u8 范围 (>255) 时返回 `Errno::Einval`.
pub fn disk_info(disk_id: u32, info_ptr: u64) -> Result<(), Errno> {
    if info_ptr == 0 {
        return Err(Errno::Efault);
    }
    if !api::validate_user_buf(info_ptr, USER_DISK_INFO_SIZE) {
        return Err(Errno::Efault);
    }
    // 有意窄化: 资源类型转换, u8 块设备 ID 范围 0-255
    let id = u8::try_from(disk_id).map_err(|_| Errno::Einval)?;
    let present = blk::hdd_is_present(id);
    let sectors = if present {
        crate::functions::intcast::low_u32_from_u64(blk::hdd_total_sectors(id))
    } else {
        0
    };
    let (name, _is_present, _total) = if present {
        blk::block_device_info(id)
    } else {
        ("", false, 0u64)
    };
    let mut model = [0u8; 64];
    let name_bytes = name.as_bytes();
    let copy_len = name_bytes.len().min(63);
    model[..copy_len].copy_from_slice(&name_bytes[..copy_len]);
    let info = UserDiskInfo {
        disk_id,
        present: u32::from(present),
        total_sectors: sectors,
        sectors,
        model,
    };
    if !api::write_struct_to_user(info_ptr, &info) {
        return Err(Errno::Efault);
    }
    Ok(())
}

/// 格式化块设备. `fstype` 为用户 C 字符串.
///
/// # Errors
/// 当指针无效时返回 `Errno::Efault`; 当 `disk_id` 超出 u8 范围时返回
/// `Errno::Einval`; 当当前身份缺少 storage 域写能力时返回
/// `Errno::Eacces`; 当设备不存在时返回 `Errno::Enoent`; 布局非法时返回
/// `Errno::Einval`; EGFS 格式化失败返回 `Errno::Eio`.
pub fn disk_format(disk_id: u32, fstype_ptr: u64) -> Result<(), Errno> {
    if fstype_ptr == 0 {
        return Err(Errno::Efault);
    }
    if !api::validate_user_ptr(fstype_ptr) {
        return Err(Errno::Efault);
    }
    // sgeg 鉴权: storage 域 required=1 (写)
    let pwm = sgeg::api::pwm_get_current();
    if !sgeg::api::pwm_has_capability(pwm, PWM_DOMAIN_STORAGE, 1) {
        return Err(Errno::Eacces);
    }
    // 有意窄化: 资源类型转换, u8 块设备 ID 范围 0-255
    let id = u8::try_from(disk_id).map_err(|_| Errno::Einval)?;
    if !blk::hdd_is_present(id) {
        return Err(Errno::Enoent);
    }
    let layout = esp::plan_layout(blk::hdd_total_sectors(id))?;
    let start = u32::try_from(layout.egfs_start).map_err(|_| Errno::Einval)?;
    if get_egfs().format_install_drive(id, start, layout.egfs_sectors) {
        Ok(())
    } else {
        Err(Errno::Eio)
    }
}

/// 块设备分区表写入.
///
/// # Errors
/// 当 `total_sectors` 为 0 或超过 `u32::MAX` 时返回 `Errno::Einval`;
/// 当 `disk_id` 超出 u8 范围时返回 `Errno::Einval`;
/// 当当前身份缺少 storage 域写能力时返回 `Errno::Eacces`;
/// 当设备不存在时返回 `Errno::Enoent`; 块设备写失败返回 `Errno::Eio`.
pub fn disk_partition(disk_id: u32, total_sectors: u64) -> Result<(), Errno> {
    if total_sectors == 0 || total_sectors > u64::from(u32::MAX) {
        return Err(Errno::Einval);
    }
    let pwm = sgeg::api::pwm_get_current();
    if !sgeg::api::pwm_has_capability(pwm, PWM_DOMAIN_STORAGE, 1) {
        return Err(Errno::Eacces);
    }
    // 有意窄化: 资源类型转换, u8 块设备 ID 范围 0-255
    let id = u8::try_from(disk_id).map_err(|_| Errno::Einval)?;
    if !blk::hdd_is_present(id) {
        return Err(Errno::Enoent);
    }
    if total_sectors > blk::hdd_total_sectors(id) {
        return Err(Errno::Einval);
    }
    esp::write_gpt(id, total_sectors)?;
    Ok(())
}

/// FAT 格式化.
///
/// # Errors
/// 当 `disk_id` 超出 u8 范围时返回 `Errno::Einval`;
/// 当当前身份缺少 storage 域写能力时返回 `Errno::Eacces`;
/// 当设备不存在返回 `Errno::Enoent`; 容量不足返回 `Errno::Einval`;
/// 块设备写失败返回 `Errno::Eio`.
pub fn fat_format(disk_id: u32) -> Result<(), Errno> {
    let pwm = sgeg::api::pwm_get_current();
    if !sgeg::api::pwm_has_capability(pwm, PWM_DOMAIN_STORAGE, 1) {
        return Err(Errno::Eacces);
    }
    // 有意窄化: 资源类型转换, u8 块设备 ID 范围 0-255
    let id = u8::try_from(disk_id).map_err(|_| Errno::Einval)?;
    esp::format_empty_esp(id)?;
    Ok(())
}

/// `boot_install(disk_id)` 策略 — 引导安装.
///
/// GPT 磁盘走标准 ESP 写入: 从安装介质的 `/boot/esp` 读取 UKI 与 BLS,
/// 重写 FAT32 ESP, 不动 GPT/保护 MBR; 无 GPT 的旧 x86_64 磁盘继续走
/// privileged 的 BIOS/MBR stage1 兼容路径. aarch64 无旧路径, 返回 ENOSYS.
#[cfg(not(feature = "kernel_test"))]
#[must_use]
pub fn boot_install_syscall(disk_id: u32) -> i64 {
    let pwm = sgeg::api::pwm_get_current();
    if !sgeg::api::pwm_has_capability(pwm, PWM_DOMAIN_STORAGE, 1) {
        return Errno::Eacces.as_ret();
    }
    let Ok(id) = u8::try_from(disk_id) else {
        return Errno::Einval.as_ret();
    };
    if !blk::hdd_is_present(id) {
        return Errno::Enoent.as_ret();
    }
    if esp::is_gpt(id) {
        return match esp::install_esp_from_root(id, pwm) {
            Ok(()) => 0,
            Err(e) => e.as_ret(),
        };
    }
    #[cfg(target_arch = "x86_64")]
    {
        crate::privileged::syscall::sys_boot_install(disk_id)
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        Errno::Enosys.as_ret()
    }
}

/// `boot_install` 非实装路径 (`kernel_test` 主机维度) — ENOSYS
#[cfg(feature = "kernel_test")]
#[must_use]
pub fn boot_install_syscall(_disk_id: u32) -> i64 {
    Errno::Enosys.as_ret()
}

/// `hotplug_status(buf`, `buf_size`) 策略 — 读取热插拔状态 (T2 批 5 自 privileged
/// 回退层迁移)
///
/// 委托 privileged 机制 `sys_hotplug_status` (unsafe 用户 buffer 写入 +
/// 驱动状态读取, 机制库). `buf_ptr` 为用户态缓冲区指针 (u64 位宽), 仅做
/// 类型转换后委托, 指针有效性由机制层校验.
#[must_use]
pub fn hotplug_status_syscall(buf_ptr: u64, buf_size: u32) -> i64 {
    crate::privileged::syscall::sys_hotplug_status(buf_ptr as *mut u8, buf_size)
}
