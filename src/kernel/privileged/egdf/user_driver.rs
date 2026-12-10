use crate::klog_info;
use crate::klog_warn;
use crate::privileged::egdf::{DeviceState, EGDFProto};
use crate::privileged::egdf::{
    NodeId, PropertyValue, devtree_clear_user_map, devtree_clear_user_mapped,
    devtree_clear_user_mapped_by_pid, devtree_get_node, devtree_get_user_map,
    devtree_get_user_mapped, devtree_read_irq, devtree_set_user_map, devtree_set_user_mapped,
};
use crate::privileged::irq::{SoftirqVec, open_softirq, raise_softirq};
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
use alloc::alloc::alloc_zeroed;
use core::alloc::Layout;
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, Ordering};

const MAX_MMIO_SIZE: usize = 256 * 1024 * 1024;

/// EGDF IRQ 路由表容量（覆盖 aarch64 `GICv3` 的 1024 个 INTID）。
const MAX_EGDF_IRQ: usize = 1024;

/// 用户态驱动的 IRQ 通知信号（SIGUSR1）.
const EGDF_IRQ_SIGNAL: u32 = 10;

/// 路由表整块放在堆上，避免 1024 项静态表把内核 `.bss` 推大后改变
/// 引导期 initrd/交换区落位（QEMU 带盘腿对该布局敏感）。
struct IrqRoutes {
    /// IRQ → 设备节点路由（0 表示未占用）.
    node: [AtomicU32; MAX_EGDF_IRQ],
    /// IRQ 到达序号；信号会合并，但序号不丢.
    seq: [AtomicU32; MAX_EGDF_IRQ],
    /// 硬中断已屏蔽该线，等待用户态 ACK.
    masked: [AtomicBool; MAX_EGDF_IRQ],
    /// 已进入待投递队列（softirq 尚未消费）.
    pending: [AtomicBool; MAX_EGDF_IRQ],
}

/// 堆上路由表的唯一发布点；null 表示尚未分配.
static IRQ_ROUTES: AtomicPtr<IrqRoutes> = AtomicPtr::new(core::ptr::null_mut());

/// 读取已发布的 IRQ 路由表；硬中断路径使用，不做分配.
fn irq_routes() -> Option<&'static IrqRoutes> {
    let ptr = IRQ_ROUTES.load(Ordering::Acquire);
    if ptr.is_null() {
        return None;
    }
    // SAFETY: 指针只由 `ensure_irq_routes` 以 Release 发布一次，指向
    // `alloc_zeroed` 泄漏的 `IrqRoutes`；此后永不释放，且字段均为原子类型。
    Some(unsafe { &*ptr })
}

/// 幂等分配并发布 IRQ 路由表；仅进程/启动上下文可调用.
fn ensure_irq_routes() -> Option<&'static IrqRoutes> {
    if let Some(routes) = irq_routes() {
        return Some(routes);
    }
    // SAFETY: 按 `IrqRoutes` 的真实布局分配；全零字节即所有原子字段的初始值
    // （0 / false）。分配结果只发布、不释放，故不存在别名写者。
    let raw = unsafe { alloc_zeroed(Layout::new::<IrqRoutes>()) };
    if raw.is_null() {
        klog_warn!(Driver, "EGDF: IRQ route table allocation failed");
        return None;
    }
    // SAFETY: `raw` 已判非空，且由 `Layout::new::<IrqRoutes>()` 分配，满足对齐。
    let ptr = unsafe { core::ptr::NonNull::new_unchecked(raw) }
        .cast::<IrqRoutes>()
        .as_ptr();
    if IRQ_ROUTES
        .compare_exchange(
            core::ptr::null_mut(),
            ptr,
            Ordering::AcqRel,
            Ordering::Acquire,
        )
        .is_err()
    {
        // 另一线程已发布；本线程刚分配的块不再使用（不释放，避免与已发布表混淆）。
        return irq_routes();
    }
    irq_routes()
}

/// 返回指定线是否已被内核 handler 占用.
///
/// x86 只开放 legacy `<16`；`irq >= 16` 当前没有 vector→EGDF 路由，按已占用
/// 处理（fail-closed）。aarch64 查询 GIC 设备 SPI 分发表。
#[cfg(target_arch = "x86_64")]
fn kernel_irq_owned(irq: u32) -> bool {
    if irq >= 16 {
        return true;
    }
    let Ok(line) = u8::try_from(irq) else {
        return true;
    };
    crate::privileged::idt::IdtManager::irq_has_handler(line)
}

/// 返回指定线是否已被内核 handler 占用（aarch64 GIC SPI）.
#[cfg(target_arch = "aarch64")]
fn kernel_irq_owned(irq: u32) -> bool {
    crate::privileged::arch::aarch64::gic::device_spi_has_handler(irq)
}

/// 该线是否具备 EGDF mask/unmask 能力.
#[cfg(target_arch = "x86_64")]
fn egdf_irq_maskable(irq: u32) -> bool {
    irq < 16
}

/// 该线是否具备 EGDF mask/unmask 能力（合法 SPI）.
#[cfg(target_arch = "aarch64")]
fn egdf_irq_maskable(irq: u32) -> bool {
    crate::privileged::arch::aarch64::gic::is_spi(irq)
        && crate::privileged::arch::aarch64::gic::is_valid_irq(irq)
}

/// 屏蔽一条 IRQ 线；失败时返回 `false`.
#[cfg(target_arch = "x86_64")]
fn egdf_irq_mask(irq: u32) -> bool {
    let Ok(line) = u8::try_from(irq) else {
        return false;
    };
    crate::privileged::idt::IdtManager::disable_irq(line);
    true
}

/// 解屏蔽一条 IRQ 线；失败时返回 `false`.
#[cfg(target_arch = "x86_64")]
fn egdf_irq_unmask(irq: u32) -> bool {
    let Ok(line) = u8::try_from(irq) else {
        return false;
    };
    crate::privileged::idt::IdtManager::enable_irq(line);
    true
}

/// 屏蔽一条 GIC SPI；失败时返回 `false`.
#[cfg(target_arch = "aarch64")]
fn egdf_irq_mask(irq: u32) -> bool {
    if !egdf_irq_maskable(irq) {
        return false;
    }
    // SAFETY: 调用点在 bind/硬中断路径，GIC Distributor 已在启动期初始化；
    // `is_valid_irq` 已判 INTID 落在 GICv3 范围内，`disable_spi` 只写 GICD_ICENABLER。
    unsafe {
        crate::privileged::arch::aarch64::gic::disable_spi(irq);
    }
    true
}

/// 解屏蔽一条 GIC SPI；失败时返回 `false`.
#[cfg(target_arch = "aarch64")]
fn egdf_irq_unmask(irq: u32) -> bool {
    if !egdf_irq_maskable(irq) {
        return false;
    }
    // SAFETY: 同 `egdf_irq_mask`，Distributor 已初始化且 INTID 已判界；
    // `enable_spi` 只写 GICD_ISENABLER。
    unsafe {
        crate::privileged::arch::aarch64::gic::enable_spi(irq);
    }
    true
}

/// 为节点占用一条 IRQ 线；同一条线只允许一个用户节点。
fn irq_route_claim(node_id: NodeId, irq: u32) -> Result<(), UserDriverError> {
    if irq as usize >= MAX_EGDF_IRQ {
        return Err(UserDriverError::new(ERR_INVALID_STATE));
    }
    if !egdf_irq_maskable(irq) || kernel_irq_owned(irq) {
        return Err(UserDriverError::new(ERR_NOT_AUTHORIZED));
    }
    let Some(routes) = ensure_irq_routes() else {
        return Err(UserDriverError::new(ERR_OOM));
    };

    if routes.node[irq as usize]
        .compare_exchange(0, node_id, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return Err(UserDriverError::new(ERR_INVALID_STATE));
    }

    // 首次占用必须打开平台线：x86 IOAPIC 启动期把所有重定向项置为 masked，
    // 无内核 handler 的线不会在注册阶段被解屏蔽；若这里不解屏蔽，用户态永远
    // 收不到第一条 IRQ。先屏蔽再重置状态，避免旧路由残留的硬中断在重置窗口
    // 里抢先把 `masked/pending` 置位；最后先发布未屏蔽、再真正解屏蔽。
    #[cfg(not(feature = "host-test"))]
    {
        if !egdf_irq_mask(irq) {
            routes.node[irq as usize].store(0, Ordering::Release);
            return Err(UserDriverError::new(ERR_INVALID_STATE));
        }
        routes.seq[irq as usize].store(0, Ordering::Release);
        routes.pending[irq as usize].store(false, Ordering::Release);
        routes.masked[irq as usize].store(false, Ordering::Release);
        if !egdf_irq_unmask(irq) {
            routes.masked[irq as usize].store(true, Ordering::Release);
            routes.node[irq as usize].store(0, Ordering::Release);
            return Err(UserDriverError::new(ERR_INVALID_STATE));
        }
    }
    #[cfg(feature = "host-test")]
    {
        routes.seq[irq as usize].store(0, Ordering::Release);
        routes.pending[irq as usize].store(false, Ordering::Release);
    }
    Ok(())
}

/// bind 完成后补抬 softirq：若首个中断在 `user_mapped` 发布前到达，softirq
/// 会保留 pending 位，这里负责把它消费掉。
fn irq_route_kick(irq: u32) {
    if irq as usize >= MAX_EGDF_IRQ {
        return;
    }
    let Some(routes) = irq_routes() else {
        return;
    };
    if routes.pending[irq as usize].load(Ordering::Acquire) {
        raise_softirq(SoftirqVec::EgdfIrq);
    }
}

/// 释放节点占用的 IRQ 线；成功释放时解屏蔽，避免线永久停投.
fn irq_route_release(node_id: NodeId, irq: u32) {
    if irq as usize >= MAX_EGDF_IRQ {
        return;
    }
    let Some(routes) = irq_routes() else {
        return;
    };
    if routes.node[irq as usize]
        .compare_exchange(node_id, 0, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    // 只有确实屏蔽过才解屏蔽；未通知过的路由释放不应触碰平台中断控制器
    // （host 单测与早期失败路径都不会执行 privileged 端口/MMIO 访问）。
    if routes.masked[irq as usize].swap(false, Ordering::AcqRel) {
        let _ = egdf_irq_unmask(irq);
    }
    routes.pending[irq as usize].store(false, Ordering::Release);
}

/// 释放某进程持有的全部 IRQ 线（进程退出清理）.
fn irq_route_release_by_pid(pid: u32) {
    let Some(routes) = irq_routes() else {
        return;
    };
    for (irq, node) in routes.node.iter().enumerate() {
        let node_id = node.load(Ordering::Acquire);
        if node_id == 0 {
            continue;
        }
        if devtree_get_user_mapped(node_id) == Some(pid) {
            irq_route_release(node_id, u32::try_from(irq).unwrap_or(u32::MAX));
        }
    }
}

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

    // DP-3b: 有中断线的节点在 bind 时就必须通过 IRQ 能力与独占线准入；
    // 无中断线的纯 MMIO/轮询设备仍允许绑定。
    if let Some(irq) = devtree_read_irq(node_id) {
        if !has_device_cap(pwm, DEVICE_CAP_IRQ) {
            klog_warn!(
                Driver,
                "EGDF: PWM {} lacks DEVICE_CAP_IRQ for node {} irq {}",
                pwm,
                node_id,
                irq
            );
            return Err(UserDriverError::new(ERR_NOT_AUTHORIZED));
        }
        irq_route_claim(node_id, irq)?;
    }

    devtree_set_user_mapped(node_id, pid);

    // 首个中断可能在本进程 user_mapped 发布前到达；对保留的 pending 补抬。
    if let Some(irq) = devtree_read_irq(node_id) {
        irq_route_kick(irq);
    }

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

    // DP-3b: 先释放 IRQ 独占并解屏蔽，再拆 MMIO；否则进程退出后线会永久停投。
    if let Some(irq) = devtree_read_irq(node_id) {
        irq_route_release(node_id, irq);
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

/// 注册 EGDF IRQ 的 softirq 投递处理器（启动期调用一次）.
pub fn egdf_irq_init() {
    // 路由表延迟到首个 bind 再分配：启动期分配会改变 initrd/磁盘缓冲落位，
    // QEMU 带盘腿对引导期内存布局敏感；未分配时硬中断回退直接返回 false。
    open_softirq(SoftirqVec::EgdfIrq, egdf_irq_softirq);
}

/// 硬中断回退入口：屏蔽 IRQ 线、记数并排队 softirq 投递.
///
/// 返回 `true` 表示该线已由 EGDF 路由接管（不表示信号已送达用户态）。
/// 无路由、mask 失败或线不可屏蔽时返回 `false`，调用方照常完成 EOI。
#[must_use]
pub fn egdf_irq_notify(irq: u32) -> bool {
    if irq as usize >= MAX_EGDF_IRQ {
        return false;
    }
    let Some(routes) = irq_routes() else {
        return false;
    };
    if routes.node[irq as usize].load(Ordering::Acquire) == 0 {
        return false;
    }

    routes.seq[irq as usize].fetch_add(1, Ordering::Relaxed);

    // 已有一条 pending：线在首次到达时已经屏蔽，后续中断只记数不重复排队。
    if routes.pending[irq as usize].swap(true, Ordering::AcqRel) {
        return true;
    }

    if !egdf_irq_mask(irq) {
        routes.pending[irq as usize].store(false, Ordering::Release);
        return false;
    }
    routes.masked[irq as usize].store(true, Ordering::Release);

    // 与 `irq_route_release` 的 CAS 0 竞态：若释放已先把路由摘掉，本次 mask
    // 可能落在释放的 unmask 之后；这里重新确认占线者，发现已被摘除就撤回
    // mask/pending，避免线永久停投。
    if routes.node[irq as usize].load(Ordering::Acquire) == 0 {
        routes.masked[irq as usize].store(false, Ordering::Release);
        routes.pending[irq as usize].store(false, Ordering::Release);
        let _ = egdf_irq_unmask(irq);
        return false;
    }

    raise_softirq(SoftirqVec::EgdfIrq);
    true
}

/// EGDF IRQ softirq：把已屏蔽线的事件投递给绑定的用户进程.
///
/// 信号仍会合并（同一时刻只有一个 pending SIGUSR1），但 `IRQ_SEQ` 为每次
/// 硬中断递增，用户可用 `INFO.reserved[0]` 读取真实到达次数并补处理。
fn egdf_irq_softirq() {
    let Some(routes) = irq_routes() else {
        return;
    };
    for irq in 0..MAX_EGDF_IRQ {
        if !routes.pending[irq].swap(false, Ordering::AcqRel) {
            continue;
        }
        let node_id = routes.node[irq].load(Ordering::Acquire);
        if node_id == 0 {
            continue;
        }
        let Some(pid) = devtree_get_user_mapped(node_id) else {
            // bind 尚未发布 user_mapped；保留 pending，bind 完成后由
            // `irq_route_kick` 补抬。
            routes.pending[irq].store(true, Ordering::Release);
            continue;
        };
        if !process_exists(pid) {
            irq_route_release(node_id, u32::try_from(irq).unwrap_or(u32::MAX));
            continue;
        }
        let Some(pwm) = process_get_pwm(pid) else {
            irq_route_release(node_id, u32::try_from(irq).unwrap_or(u32::MAX));
            continue;
        };
        if !has_device_cap(pwm, DEVICE_CAP_IRQ) {
            irq_route_release(node_id, u32::try_from(irq).unwrap_or(u32::MAX));
            continue;
        }
        process_signal_pending_set(pid, EGDF_IRQ_SIGNAL);
    }
}

/// 用户态 ACK：确认设备中断源已处理，解屏蔽该线.
///
/// `pid` 必须是当前占线进程；未占线、pid 不匹配或缺少 `DEVICE_CAP_IRQ`
/// 时返回错误。重复 ACK 为幂等成功（线已经解屏蔽）。
/// # Errors
/// 线路未占用、pid 不匹配、缺少 IRQ 能力或平台解屏蔽失败时返回 Err。
pub fn egdf_irq_ack(irq: u32, pid: u32, pwm: u64) -> Result<(), UserDriverError> {
    if irq as usize >= MAX_EGDF_IRQ {
        return Err(UserDriverError::new(ERR_INVALID_STATE));
    }
    let Some(routes) = irq_routes() else {
        return Err(UserDriverError::new(ERR_NOT_FOUND));
    };
    let node_id = routes.node[irq as usize].load(Ordering::Acquire);
    if node_id == 0 {
        return Err(UserDriverError::new(ERR_NOT_FOUND));
    }
    if devtree_get_user_mapped(node_id) != Some(pid) {
        return Err(UserDriverError::new(ERR_NOT_AUTHORIZED));
    }
    if !has_device_cap(pwm, DEVICE_CAP_IRQ) {
        return Err(UserDriverError::new(ERR_NOT_AUTHORIZED));
    }
    // 先清 masked 再解屏蔽。不在这里清 pending：可能有一条 notify 已进入
    // mask/排队路径，清 pending 会把它丢掉；保留 pending 最多产生一次
    // 多余信号，不会丢事件。解屏蔽后若 pending 仍在，补抬 softirq。
    // CAS 失败说明线已经解屏蔽（重复 ACK），保持幂等。
    if routes.masked[irq as usize]
        .compare_exchange(true, false, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return Ok(());
    }
    if !egdf_irq_unmask(irq) {
        routes.masked[irq as usize].store(true, Ordering::Release);
        return Err(UserDriverError::new(ERR_INVALID_STATE));
    }
    if routes.pending[irq as usize].load(Ordering::Acquire) {
        raise_softirq(SoftirqVec::EgdfIrq);
    }
    Ok(())
}

/// 查询 IRQ 路由状态：`(seq, masked, pending)`；未占用返回 `None`.
#[must_use]
pub fn egdf_irq_info(irq: u32) -> Option<(u32, bool, bool)> {
    if irq as usize >= MAX_EGDF_IRQ {
        return None;
    }
    let routes = irq_routes()?;
    if routes.node[irq as usize].load(Ordering::Acquire) == 0 {
        return None;
    }
    Some((
        routes.seq[irq as usize].load(Ordering::Acquire),
        routes.masked[irq as usize].load(Ordering::Acquire),
        routes.pending[irq as usize].load(Ordering::Acquire),
    ))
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
    // 先释放 IRQ 路由并解屏蔽，再清 user_mapped；反序会让已退出进程的线
    // 保持 masked，后续进程无法再收到该线。
    irq_route_release_by_pid(pid);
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

    #[test]
    fn irq_route_is_exclusive_and_releasable() {
        let irq = 5u32;
        let node_a = 0xA001u32;
        let node_b = 0xB002u32;

        assert!(irq_route_claim(node_a, irq).is_ok());
        assert_eq!(egdf_irq_info(irq), Some((0, false, false)));

        // 同一条线第二个节点必须被拒绝。
        let err = irq_route_claim(node_b, irq).unwrap_err();
        assert_eq!(err.code(), ERR_INVALID_STATE);

        irq_route_release(node_a, irq);
        assert_eq!(egdf_irq_info(irq), None);

        // 释放后可重新占用。
        assert!(irq_route_claim(node_b, irq).is_ok());
        irq_route_release(node_b, irq);
    }

    #[test]
    fn irq_route_released_on_process_cleanup() {
        let irq = 6u32;
        let pid = 2001u32;

        crate::privileged::egdf::devtree::devtree_init_boot();
        let node = crate::privileged::egdf::devtree::devtree_create_node_impl(
            "irq_cleanup_node",
            EGDFProto::Other,
            None,
        )
        .unwrap();
        devtree_set_user_mapped(node, pid);
        assert!(irq_route_claim(node, irq).is_ok());
        egdf_process_cleanup(pid);
        assert_eq!(egdf_irq_info(irq), None);
    }

    #[test]
    fn irq_ack_without_device_cap_is_denied() {
        let irq = 7u32;
        let node = 0xA004u32;
        let pid = 3001u32;

        assert!(irq_route_claim(node, irq).is_ok());
        // 非占线 pid 不得 ACK；pwm=0 在 host 测试里视为全能力，故用 pid 负控制。
        let err = egdf_irq_ack(irq, pid + 1, 0).unwrap_err();
        assert_eq!(err.code(), ERR_NOT_AUTHORIZED);
        irq_route_release(node, irq);
    }
}
