use crate::klog_info;
use crate::klog_warn;
use crate::privileged::egdf::{DeviceState, EGDFProto};
use crate::privileged::egdf::{
    NodeId, PropertyValue, devtree_clear_user_map, devtree_clear_user_mapped,
    devtree_clear_user_mapped_by_pid, devtree_get_node, devtree_get_user_map,
    devtree_get_user_mapped, devtree_set_user_map, devtree_set_user_mapped,
};
#[cfg(target_arch = "x86_64")]
use crate::privileged::mm::get_vmm;
use crate::privileged::mm::{MmStruct, Vma, VmaType};
use crate::privileged::mm::{PAGE_SIZE, PageFlags, PhysAddr, VirtAddr};
use crate::privileged::proc::{
    process_dec_ref, process_exists, process_get_cr3, process_get_pwm, process_try_inc_ref,
};
use crate::privileged::sgeg::engine;
use crate::privileged::sgeg::{
    CAP_DOMAIN_DEVICE, DEVICE_CAP_BIND, DEVICE_CAP_IRQ, DEVICE_CAP_MMIO,
};
use crate::privileged::sgeg::{CapBits, CapDomain};

const MAX_MMIO_SIZE: usize = 256 * 1024 * 1024;

/// 用户态设备驱动操作返回的错误码封装 (负 errno 语义).
pub struct UserDriverError {
    code: i32,
}

impl UserDriverError {
    /// 以负 errno 码构造错误.
    #[must_use]
    pub const fn new(code: i32) -> Self {
        Self { code }
    }
    /// 返回内部错误码.
    #[must_use]
    pub const fn code(&self) -> i32 {
        self.code
    }
}

/// 操作成功.
pub const ERR_OK: i32 = 0;
/// 进程或设备节点不存在.
pub const ERR_NOT_FOUND: i32 = -1;
/// PWM 缺少所需设备能力.
pub const ERR_NOT_AUTHORIZED: i32 = -2;
/// 节点状态不允许该操作.
pub const ERR_INVALID_STATE: i32 = -3;
/// 节点缺少可映射的 MMIO 资源.
pub const ERR_NO_MMIO: i32 = -4;
/// 节点已绑定到其他进程.
pub const ERR_PID_MISMATCH: i32 = -5;
/// 内存或地址空间不足.
pub const ERR_OOM: i32 = -6;

fn has_device_cap(pwm: u64, required: u64) -> bool {
    engine::check(pwm, CapDomain(CAP_DOMAIN_DEVICE), CapBits(required))
}

/// 校验节点 MMIO 资源，返回 `(phys_addr, size_bytes)`.
fn node_mmio_resources(
    node: &crate::privileged::egdf::EGDFNode,
    node_id: NodeId,
) -> Result<(u64, usize), UserDriverError> {
    let phys_addr: u64 = match node.get_prop("reg") {
        Some(PropertyValue::U64(addr)) => *addr,
        Some(PropertyValue::U32(addr)) => u64::from(*addr),
        _ => return Err(UserDriverError::new(ERR_NO_MMIO)),
    };

    let size: u64 = match node.get_prop("size") {
        Some(PropertyValue::U64(sz)) => *sz,
        Some(PropertyValue::U32(sz)) => u64::from(*sz),
        _ => PAGE_SIZE,
    };

    if size == 0 || phys_addr == 0 {
        return Err(UserDriverError::new(ERR_NO_MMIO));
    }

    let mmio_size = crate::privileged::glue::usize_from_u64(size);
    if mmio_size > MAX_MMIO_SIZE {
        klog_warn!(
            Driver,
            "EGDF: node {} MMIO size {} exceeds MAX_MMIO_SIZE {}",
            node_id,
            mmio_size,
            MAX_MMIO_SIZE
        );
        return Err(UserDriverError::new(ERR_NO_MMIO));
    }
    if phys_addr.checked_add(size).is_none() {
        return Err(UserDriverError::new(ERR_NO_MMIO));
    }
    Ok((phys_addr, mmio_size))
}

/// 将设备树节点绑定到指定用户进程, 使该进程获得该设备的独占访问权。
/// # Errors
/// PWM 缺少 `DEVICE_CAP_BIND` 权限、进程不存在、节点不存在、节点状态非法或节点已被其他进程占用时返回 Err。
pub fn devtree_bind_user_device(
    node_id: NodeId,
    pid: u32,
    pwm: u64,
) -> Result<(), UserDriverError> {
    if !has_device_cap(pwm, DEVICE_CAP_BIND) {
        klog_warn!(
            Driver,
            "EGDF: PWM {} lacks DEVICE_CAP_BIND for node {}",
            pwm,
            node_id
        );
        return Err(UserDriverError::new(ERR_NOT_AUTHORIZED));
    }

    if !process_exists(pid) {
        return Err(UserDriverError::new(ERR_NOT_FOUND));
    }

    let Some(node) = devtree_get_node(node_id) else {
        return Err(UserDriverError::new(ERR_NOT_FOUND));
    };

    if node.state != DeviceState::Ready {
        return Err(UserDriverError::new(ERR_INVALID_STATE));
    }

    if node.proto == EGDFProto::Bus {
        return Err(UserDriverError::new(ERR_INVALID_STATE));
    }

    if !crate::privileged::egdf::devtree::devtree_user_driver_capable(node_id) {
        klog_warn!(
            Driver,
            "EGDF: node {} is not marked user-driver capable; bind denied",
            node_id
        );
        return Err(UserDriverError::new(ERR_NOT_AUTHORIZED));
    }

    if node.user_mapped.is_some() {
        return Err(UserDriverError::new(ERR_INVALID_STATE));
    }

    devtree_set_user_mapped(node_id, pid);

    klog_info!(
        Driver,
        "EGDF: device node {} bound to user pid={} pwm={}",
        node_id,
        pid,
        pwm
    );
    Ok(())
}

/// 解除设备树节点与用户进程的绑定, 并卸载进程虚拟地址空间中映射的设备 MMIO 范围。
/// # Errors
/// PWM 缺少 `DEVICE_CAP_BIND` 权限、进程不存在、节点不存在、节点映射的 PID 不匹配或节点未处于可解绑状态时返回 Err。
pub fn devtree_unbind_user_device(
    node_id: NodeId,
    pid: u32,
    pwm: u64,
    mm: &MmStruct,
) -> Result<(), UserDriverError> {
    if !has_device_cap(pwm, DEVICE_CAP_BIND) {
        return Err(UserDriverError::new(ERR_NOT_AUTHORIZED));
    }

    let Some(node) = devtree_get_node(node_id) else {
        return Err(UserDriverError::new(ERR_NOT_FOUND));
    };

    match node.user_mapped {
        Some(mapped_pid) if mapped_pid == pid => {}
        Some(_) => return Err(UserDriverError::new(ERR_PID_MISMATCH)),
        None => return Err(UserDriverError::new(ERR_INVALID_STATE)),
    }

    // DP-3: 只卸载该节点记录的 MMIO 映射，不再清空进程地址空间里的全部
    // Device VMA —— 否则多设备用户驱动会互相拆掉对方的映射。
    let node_map = devtree_get_user_map(node_id);
    if let Some((virt_addr, size)) = node_map {
        let pages = size.div_ceil(crate::privileged::glue::usize_from_u64(PAGE_SIZE));
        let cr3 = {
            if !process_try_inc_ref(pid) {
                return Err(UserDriverError::new(ERR_NOT_FOUND));
            }
            match process_get_cr3(pid) {
                Some(c) if c != 0 => c,
                _ => {
                    process_dec_ref(pid);
                    return Err(UserDriverError::new(ERR_NOT_FOUND));
                }
            }
        };

        for i in 0..pages {
            let page_virt = VirtAddr(
                (virt_addr + i * crate::privileged::glue::usize_from_u64(PAGE_SIZE)) as u64,
            );
            #[cfg(target_arch = "x86_64")]
            get_vmm().unmap_page_in_table(cr3, page_virt);
            #[cfg(target_arch = "aarch64")]
            crate::privileged::mm::vmm::Aarch64Vmm::unmap_page_in_table(cr3, page_virt);
        }

        mm.remove_range(
            virt_addr,
            virt_addr + pages * crate::privileged::glue::usize_from_u64(PAGE_SIZE),
            cr3,
        );
        process_dec_ref(pid);
        devtree_clear_user_map(node_id);
    }

    devtree_clear_user_mapped(node_id);
    Ok(())
}

/// 将设备节点的 MMIO 资源映射到用户进程地址空间, 返回映射基址。
/// # Errors
/// PWM 缺少 `DEVICE_CAP_MMIO` 权限、进程或节点不存在、节点映射的 PID 不匹配、节点状态非法、缺少 reg 属性、物理地址或大小非法或内存不足时返回 Err。
pub fn devtree_map_user_device(
    node_id: NodeId,
    pid: u32,
    pwm: u64,
    mm: &MmStruct,
) -> Result<usize, UserDriverError> {
    if !has_device_cap(pwm, DEVICE_CAP_MMIO) {
        return Err(UserDriverError::new(ERR_NOT_AUTHORIZED));
    }

    let Some(node) = devtree_get_node(node_id) else {
        return Err(UserDriverError::new(ERR_NOT_FOUND));
    };

    match node.user_mapped {
        Some(mapped_pid) if mapped_pid == pid => {}
        Some(_) => return Err(UserDriverError::new(ERR_PID_MISMATCH)),
        None => return Err(UserDriverError::new(ERR_INVALID_STATE)),
    }

    if devtree_get_user_map(node_id).is_some() {
        klog_warn!(
            Driver,
            "EGDF: node {} already has a user MMIO mapping; duplicate map denied",
            node_id
        );
        return Err(UserDriverError::new(ERR_INVALID_STATE));
    }

    let (phys_addr, mmio_size) = node_mmio_resources(&node, node_id)?;
    let pages = mmio_size.div_ceil(crate::privileged::glue::usize_from_u64(PAGE_SIZE));
    let map_len = pages * crate::privileged::glue::usize_from_u64(PAGE_SIZE);

    let Some(map_base) = mm.find_free_range(map_len) else {
        return Err(UserDriverError::new(ERR_OOM));
    };

    let page_flags =
        PageFlags::PRESENT | PageFlags::WRITABLE | PageFlags::USER | PageFlags::CACHE_DISABLE;

    let cr3 = {
        if !process_try_inc_ref(pid) {
            return Err(UserDriverError::new(ERR_NOT_FOUND));
        }
        match process_get_cr3(pid) {
            Some(c) if c != 0 => c,
            _ => {
                process_dec_ref(pid);
                return Err(UserDriverError::new(ERR_NOT_FOUND));
            }
        }
    };

    for i in 0..pages {
        let page_phys = PhysAddr(phys_addr + (i as u64 * PAGE_SIZE));
        let page_virt =
            VirtAddr((map_base + i * crate::privileged::glue::usize_from_u64(PAGE_SIZE)) as u64);
        crate::privileged::mm::Vmm::map_page_in_table(cr3, page_virt, page_phys, page_flags);
    }

    let vma = Vma::new(
        map_base,
        map_base + pages * crate::privileged::glue::usize_from_u64(PAGE_SIZE),
        page_flags,
        VmaType::Device,
    );
    if mm.insert_vma(vma).is_err() {
        for i in 0..pages {
            let unmap_virt = VirtAddr(
                (map_base + i * crate::privileged::glue::usize_from_u64(PAGE_SIZE)) as u64,
            );
            #[cfg(target_arch = "x86_64")]
            get_vmm().unmap_page_in_table(cr3, unmap_virt);
            #[cfg(target_arch = "aarch64")]
            crate::privileged::mm::vmm::Aarch64Vmm::unmap_page_in_table(cr3, unmap_virt);
        }
        process_dec_ref(pid);
        return Err(UserDriverError::new(ERR_OOM));
    }

    process_dec_ref(pid);

    klog_info!(
        Driver,
        "EGDF: mapped MMIO for node {} (phys=0x{:X} size={}) → user VA=0x{:X}",
        node_id,
        phys_addr,
        mmio_size,
        map_base
    );
    devtree_set_user_map(node_id, map_base, map_len);
    Ok(map_base)
}

/// 解除设备节点的 MMIO 映射, 将指定虚拟地址范围从用户进程地址空间移除。
/// # Errors
/// PWM 缺少 `DEVICE_CAP_MMIO` 权限、进程不存在、节点不存在或节点映射的 PID 不匹配时返回 Err。
pub fn devtree_unmap_user_device(
    node_id: NodeId,
    pid: u32,
    pwm: u64,
    mm: &MmStruct,
    virt_addr: usize,
    size: usize,
) -> Result<(), UserDriverError> {
    if !has_device_cap(pwm, DEVICE_CAP_MMIO) {
        return Err(UserDriverError::new(ERR_NOT_AUTHORIZED));
    }

    let Some(node) = devtree_get_node(node_id) else {
        return Err(UserDriverError::new(ERR_NOT_FOUND));
    };

    match node.user_mapped {
        Some(mapped_pid) if mapped_pid == pid => {}
        Some(_) => return Err(UserDriverError::new(ERR_PID_MISMATCH)),
        None => return Err(UserDriverError::new(ERR_INVALID_STATE)),
    }

    let Some((mapped_virt, mapped_size)) = devtree_get_user_map(node_id) else {
        return Err(UserDriverError::new(ERR_INVALID_STATE));
    };
    if virt_addr != mapped_virt || size != mapped_size {
        klog_warn!(
            Driver,
            "EGDF: unmap range mismatch for node {} (requested 0x{:X}+{}, recorded 0x{:X}+{})",
            node_id,
            virt_addr,
            size,
            mapped_virt,
            mapped_size
        );
        return Err(UserDriverError::new(ERR_INVALID_STATE));
    }

    if size == 0 {
        return Ok(());
    }

    let pages = size.div_ceil(crate::privileged::glue::usize_from_u64(PAGE_SIZE));
    if virt_addr.checked_add(size).is_none() {
        return Err(UserDriverError::new(ERR_NO_MMIO));
    }

    let cr3 = {
        if !process_try_inc_ref(pid) {
            return Err(UserDriverError::new(ERR_NOT_FOUND));
        }
        match process_get_cr3(pid) {
            Some(c) if c != 0 => c,
            _ => {
                process_dec_ref(pid);
                return Err(UserDriverError::new(ERR_NOT_FOUND));
            }
        }
    };

    for i in 0..pages {
        let page_virt =
            VirtAddr((virt_addr + i * crate::privileged::glue::usize_from_u64(PAGE_SIZE)) as u64);
        #[cfg(target_arch = "x86_64")]
        get_vmm().unmap_page_in_table(cr3, page_virt);
        #[cfg(target_arch = "aarch64")]
        crate::privileged::mm::vmm::Aarch64Vmm::unmap_page_in_table(cr3, page_virt);
    }

    mm.remove_range(
        virt_addr,
        virt_addr + pages * crate::privileged::glue::usize_from_u64(PAGE_SIZE),
        cr3,
    );

    devtree_clear_user_map(node_id);

    process_dec_ref(pid);

    Ok(())
}

/// 按硬件中断线转发 IRQ 给绑定该线的用户驱动.
///
/// 仅当设备树中存在 `interrupts == irq` 且该节点已绑定用户进程时返回 `true`。
/// 调用方应为未注册内核 handler 的 IRQ 分发回退路径；内核已占用设备不应
/// 再向用户态重复投递。
#[must_use]
pub fn egdf_irq_notify(irq: u8) -> bool {
    crate::privileged::egdf::devtree::devtree_find_by_irq(irq).is_some_and(egdf_forward_irq)
}

/// 向绑定的用户进程投递 IRQ 信号 (SIGUSR1); 未绑定或缺少 IRQ 能力时返回 `false`.
#[must_use]
pub fn egdf_forward_irq(node_id: NodeId) -> bool {
    let Some(pid) = devtree_get_user_mapped(node_id) else {
        return false;
    };

    let Some(pwm) = process_get_pwm(pid) else {
        return false;
    };

    if !has_device_cap(pwm, DEVICE_CAP_IRQ) {
        return false;
    }

    process_signal_pending_set(pid, 10);

    true
}

// SAFETY: FFI 导出函数，通过 C ABI 与外部代码互操作
#[unsafe(no_mangle)]
/// FFI 入口: 将设备节点绑定到用户进程, 返回 0 或负 errno.
pub extern "C" fn user_driver_bind(node_id: u32, pid: u32, pwm: u64) -> i32 {
    match devtree_bind_user_device(node_id, pid, pwm) {
        Ok(()) => 0,
        Err(e) => e.code(),
    }
}

// SAFETY: FFI 导出函数，通过 C ABI 与外部代码互操作
#[unsafe(no_mangle)]
/// FFI 入口: 解除设备节点与用户进程的绑定 (含 MMIO 卸载), 返回 0 或负 errno.
///
/// # Safety
/// `mm` 必须为有效 `MmStruct` 指针 (或 NULL), 且在调用期间不释放。
pub unsafe extern "C" fn user_driver_unbind(
    node_id: u32,
    pid: u32,
    pwm: u64,
    mm: *const MmStruct,
) -> i32 {
    if mm.is_null() {
        return ERR_NOT_FOUND;
    }
    // SAFETY: mm 由 FFI 调用方传入且非 NULL 已在上方早退; 本处只构造 &MmStruct
    // 共享借用并传给 devtree_unbind_user_device, 不写入该结构.
    let mm_ref = unsafe { &*mm };
    match devtree_unbind_user_device(node_id, pid, pwm, mm_ref) {
        Ok(()) => 0,
        Err(e) => e.code(),
    }
}

/// 向目标进程设置待处理信号 (SIGUSR1=10 for IRQ delivery).
/// 通过进程引用计数保护, 确保目标进程在信号设置期间不会被销毁。
/// 信号将在返回用户空间时由信号分发框架处理。
// SAFETY: FFI 导出函数，通过 C ABI 与外部代码互操作
#[unsafe(no_mangle)]
pub extern "C" fn process_signal_pending_set(pid: u32, sig: u32) {
    if !process_try_inc_ref(pid) {
        return;
    }
    crate::privileged::proc::process_signal_pending_set(pid, sig);
    process_dec_ref(pid);
}

/// 进程退出时清理所有 EGDF 设备绑定
/// 遍历设备树, 清除该进程在所有节点上的 `user_mapped` 标记,
/// 防止残留标记导致设备节点永远无法被其他进程重新绑定
// 本函数作为 ProcessCleanupFn (Rust fn 指针) 注册到 privileged::process_cleanup,
// 无 C 符号导出需求, 故不标 `no_mangle` (P-64 第十五批: 消除 no_mangle_with_rust_abi).
pub fn egdf_process_cleanup(pid: u32) {
    devtree_clear_user_mapped_by_pid(pid);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_user_driver_error_codes() {
        assert_ne!(ERR_OK, ERR_NOT_FOUND);
        assert_ne!(ERR_NOT_AUTHORIZED, ERR_PID_MISMATCH);
        assert_ne!(ERR_INVALID_STATE, ERR_OOM);
    }

    #[test]
    fn test_user_driver_error_display() {
        let e = UserDriverError::new(ERR_NOT_FOUND);
        assert_eq!(e.code(), ERR_NOT_FOUND);
    }
}
