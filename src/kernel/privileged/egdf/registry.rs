//! 模块 `registry`。

use super::{
    Arc, AtomicU32, BlockDevice, BlockHandle, DeviceState, EGDFDevice, EGDFOps, EGDFProto,
    KernelError, KernelResult, Mutex, Ordering, Vec, devtree,
};

pub(super) static NEXT_DEVICE_ID: AtomicU32 = AtomicU32::new(1);

/// 设备注册回调 — 可由 `DevFS` 订阅, 自动创建设备节点
/// E6-9b: EGDF→DevFS 桥接
pub(super) static DEVICE_REGISTER_CALLBACK: Mutex<Option<fn(&EGDFDevice)>> = Mutex::new(None);

/// 设置设备注册回调 (由 `DevFS` 初始化时调用)
pub fn egdf_set_register_callback(cb: fn(&EGDFDevice)) {
    *DEVICE_REGISTER_CALLBACK.lock() = Some(cb);
}

/// 通知 `DevFS` 新设备已注册 (E6-9b)
///
/// 从 `EGDF_DEVICES` 中获取最后注册的设备并调用回调。
/// 这样避免 `EGDFDevice` 的 move 问题。
pub(super) fn notify_last_registered() {
    let cb = DEVICE_REGISTER_CALLBACK.lock();
    if let Some(f) = *cb {
        let devices = EGDF_DEVICES.lock();
        if let Some(dev) = devices.last() {
            f(dev);
        }
    }
}

/// 为新注册设备补建设备树节点（DP-3 生产接线）.
///
/// 根未初始化时（早期探测或 `kernel_test` 未走启动编排）静默跳过；节点缺失
/// 不应阻断设备注册本身。节点默认不允许用户态驱动接管，只有驱动显式
/// `devtree_set_user_driver_capable` 后才可 bind。
pub(super) fn attach_devtree_node(
    name: &'static str,
    proto: EGDFProto,
    device_id: u32,
    io_base: Option<u64>,
    irq: Option<u8>,
    state: DeviceState,
) {
    if devtree::devtree_root_id() == 0 {
        return;
    }
    let _ = devtree::devtree_create_device_node(name, proto, device_id, io_base, irq, state);
}

/// 全局设备注册表 (spinlock 保护, 按注册次序排列).
pub static EGDF_DEVICES: Mutex<Vec<EGDFDevice>> = Mutex::new(Vec::new());

// ── 注册函数 ──

/// 注册一个由调用方自持裸驱动指针的设备 (不含 I/O 操作表), 返回新设备 id.
pub fn egdf_register(
    name: &'static str,
    proto: EGDFProto,
    io_base: Option<u64>,
    irq: Option<u8>,
    driver_data: *mut u8,
) -> u32 {
    let id = NEXT_DEVICE_ID.fetch_add(1, Ordering::Relaxed);
    let dev = EGDFDevice {
        id,
        name,
        proto,
        state: DeviceState::Ready,
        io_base,
        irq,
        driver_data,
        driver_owned: false,
        ops: None,
        block: None,
    };
    {
        let mut devices = EGDF_DEVICES.lock();
        devices.push(dev);
    }
    // E6-9b: 通知 DevFS 创建设备节点 (从注册表获取引用)
    notify_last_registered();
    attach_devtree_node(name, proto, id, io_base, irq, DeviceState::Ready);
    id
}

/// 注册带 I/O 操作表的设备
///
/// 这是推荐的注册方式, 使设备同时具备发现和 I/O 能力。
pub fn egdf_register_with_ops(
    name: &'static str,
    proto: EGDFProto,
    io_base: Option<u64>,
    irq: Option<u8>,
    driver_data: *mut u8,
    ops: EGDFOps,
) -> u32 {
    let id = NEXT_DEVICE_ID.fetch_add(1, Ordering::Relaxed);
    let dev = EGDFDevice {
        id,
        name,
        proto,
        state: DeviceState::Ready,
        io_base,
        irq,
        driver_data,
        driver_owned: false,
        ops: Some(ops),
        block: None,
    };
    {
        let mut devices = EGDF_DEVICES.lock();
        devices.push(dev);
    }
    notify_last_registered();
    attach_devtree_node(name, proto, id, io_base, irq, DeviceState::Ready);
    id
}

/// 注册块设备 (直接传 `&'static mut dyn BlockDevice`)
///
/// 优势:
/// - 0 unsafe (`egdf_blk_read/write` 经 [`BlockHandle`] trait dispatch)
/// - 类型安全 (驱动方必须实现 `BlockDevice` trait, 编译期检查)
///
/// # 生命周期
///
/// `dev` 必须是 `'static` (即 `Box::leak` 或静态分配). 注册时由
/// [`BlockHandle`] 接管引用; 设备移除时 `egdf_unregister_block` 先摘除
/// 注册表句柄并失败队列中的待执行请求, 在飞请求由 `Arc` 保活到驱动返回.
///
/// # Mutability 原因
///
/// `BlockDevice::blk_read/blk_write` 需要 `&mut self`, 故用 `&'static mut` 而非 `&'static`.
/// 句柄内用驱动互斥 (`BLOCK_DRIVER.block_driver`) 串行化访问, 不存在数据竞争.
pub fn egdf_register_block_dev(
    name: &'static str,
    io_base: Option<u64>,
    irq: Option<u8>,
    dev: &'static mut dyn BlockDevice,
) -> u32 {
    let id = NEXT_DEVICE_ID.fetch_add(1, Ordering::Relaxed);
    let block = Arc::new(BlockHandle::new(dev));
    let egdf_dev = EGDFDevice {
        id,
        name,
        proto: EGDFProto::Block,
        state: DeviceState::Ready,
        io_base,
        irq,
        driver_data: core::ptr::null_mut(), // 块设备走 block 句柄
        driver_owned: false,
        ops: None, // 块设备走 block 句柄
        block: Some(block),
    };
    let idx;
    {
        let mut devices = EGDF_DEVICES.lock();
        idx = crate::privileged::glue::low_u32_from_usize(devices.len());
        devices.push(egdf_dev);
    }
    notify_last_registered();
    attach_devtree_node(name, EGDFProto::Block, id, io_base, irq, DeviceState::Ready);
    idx
}

// ── 查找函数 ──

/// 按设备 id 查找其在 `EGDF_DEVICES` 中的下标.
pub fn egdf_find_by_id(id: u32) -> Option<usize> {
    EGDF_DEVICES.lock().iter().position(|d| d.id == id)
}

/// 按设备名查找其在 `EGDF_DEVICES` 中的下标.
pub fn egdf_find_by_name(name: &str) -> Option<usize> {
    EGDF_DEVICES.lock().iter().position(|d| d.name == name)
}

/// 按协议类型查找首个匹配设备在 `EGDF_DEVICES` 中的下标.
pub fn egdf_find_by_proto(proto: EGDFProto) -> Option<usize> {
    EGDF_DEVICES.lock().iter().position(|d| d.proto == proto)
}

/// 列出所有设备的 (id, 名称, 协议, 状态) 摘要.
pub fn egdf_list() -> Vec<(u32, &'static str, EGDFProto, DeviceState)> {
    EGDF_DEVICES
        .lock()
        .iter()
        .map(|d| (d.id, d.name, d.proto, d.state))
        .collect()
}

/// 返回已注册设备总数.
pub fn egdf_count() -> usize {
    EGDF_DEVICES.lock().len()
}

/// 返回指定协议类型的设备数量.
pub fn egdf_count_by_proto(proto: EGDFProto) -> usize {
    EGDF_DEVICES
        .lock()
        .iter()
        .filter(|d| d.proto == proto)
        .count()
}

/// 查找第一个网络设备, 返回其 `NetOps` + `driver_data` + MAC 地址
///
/// 供 `smoltcp_impl` 使用——协议栈不关心具体驱动类型, 只需要
/// 四个函数指针 (`send/recv/get_mac/irq`) 和 `driver_data`。
pub fn egdf_find_net_device() -> Option<(
    &'static crate::privileged::egdf::proto_net::NetOps,
    *mut u8,
    [u8; 6],
)> {
    let devices = EGDF_DEVICES.lock();
    for dev in devices.iter() {
        if dev.proto != EGDFProto::Net {
            continue;
        }
        if dev.state != DeviceState::Ready {
            continue;
        }
        if let Some(EGDFOps::Net(net_ops)) = &dev.ops {
            let mut mac = [0u8; 6];
            net_ops.get_mac(dev.driver_data, &mut mac);
            return Some((net_ops, dev.driver_data, mac));
        }
    }
    None
}

/// 以可变引用访问指定 id 的设备并对其执行闭包 (设备不存在时不执行).
pub fn egdf_with_device<F>(id: u32, f: F)
where
    F: FnOnce(&mut EGDFDevice),
{
    let mut devices = EGDF_DEVICES.lock();
    if let Some(dev) = devices.iter_mut().find(|d| d.id == id) {
        f(dev);
    }
}

/// 以可变引用访问指定 id 的设备并返回闭包结果 (设备不存在时返回 `None`).
pub fn egdf_with_device_map<T, F>(id: u32, f: F) -> Option<T>
where
    F: FnOnce(&mut EGDFDevice) -> T,
{
    let mut devices = EGDF_DEVICES.lock();
    devices.iter_mut().find(|d| d.id == id).map(f)
}

/// 从注册表移除指定 id 的设备, 返回其 `driver_data` 裸指针 (不存在时返回 `None`).
///
/// 若条目携带块设备句柄, 在释放注册表锁后移除其请求队列: 待执行请求以
/// `Busy` 完成并唤醒等待者; 在飞请求由调用方持有的 `Arc` 保活到返回.
pub fn egdf_unregister(id: u32) -> Option<*mut u8> {
    let (driver_data, block) = {
        let mut devices = EGDF_DEVICES.lock();
        let pos = devices.iter().position(|d| d.id == id)?;
        let dev = devices.remove(pos);
        (dev.driver_data, dev.block)
    };
    if let Some(block) = block {
        block.remove();
    }
    Some(driver_data)
}

/// 注销块设备 (墓碑语义, 热插拔移除路径专用)。
///
/// `drive` 是设备在 `EGDF_DEVICES` 中的索引。热插拔移除时**不物理删除**
/// 条目, 而是将其标记为 `DeviceState::Removed` 并摘除块设备句柄:
/// 物理删除会使后续设备的索引整体前移, 导致已下发到上层 (如 EGFS vdev
/// 映射) 的 `drive` 句柄指向错误设备。墓碑保持索引稳定, 后续 I/O 因状态
/// 非 `Ready` 而安全失败 (`egdf_blk_read/write` 返回 `Busy`)。
///
/// 队列移除在注册表锁外执行: 所有待执行请求以 `Busy` 完成并唤醒等待者;
/// 已进入驱动的在飞请求由 `Arc<BlockHandle>` 保活, 返回实际驱动结果。
/// 移除后 `egdf_blk_outstanding` 不再能看到已摘除句柄的在飞计数。
///
/// 返回 `true` 表示该索引处存在块设备且已成功标记移除; 索引越界 / 非块
/// 设备 / 已移除时返回 `false`。
pub fn egdf_unregister_block(drive: u8) -> bool {
    let block = {
        let mut devices = EGDF_DEVICES.lock();
        let idx = drive as usize;
        if idx >= devices.len() {
            return false;
        }
        let dev = &mut devices[idx];
        if dev.proto != EGDFProto::Block || dev.state == DeviceState::Removed {
            return false;
        }
        dev.state = DeviceState::Removed;
        dev.block.take()
    };
    // 队列移除在注册表锁外完成: 标记 removed、失败所有待执行请求并唤醒等待者.
    // 在飞请求由 Arc 句柄保活, 驱动返回后按实际结果完成.
    if let Some(block) = block {
        block.remove();
    }
    true
}

/// 设置指定 id 设备的生命周期状态.
///
/// 将块设备置为 `Removed` 时, 在释放注册表锁后失败其请求队列中的待执行
/// 请求; 这与 [`egdf_unregister_block`] 的墓碑语义一致, 但保留条目.
pub fn egdf_set_state(id: u32, state: DeviceState) {
    let block = {
        let mut devices = EGDF_DEVICES.lock();
        let Some(dev) = devices.iter_mut().find(|d| d.id == id) else {
            return;
        };
        dev.state = state;
        if state == DeviceState::Removed {
            dev.block.clone()
        } else {
            None
        }
    };
    if let Some(block) = block {
        block.remove();
    }
}

// ── 块设备 I/O (统一入口, 替代 block::hdd_*) ──

/// 在 `EGDF_DEVICES` 锁内查找块设备句柄; 返回后注册表锁已释放.
///
/// 错误口径与旧入口对齐:
/// - drive 越界 / 非块设备: `Io`;
/// - 设备已墓碑化: `Busy`;
/// - Block 条目缺少句柄: `NotSupported`.
pub(super) fn lookup_block_handle(drive: u8) -> KernelResult<Arc<BlockHandle>> {
    let devices = EGDF_DEVICES.lock();
    let idx = drive as usize;
    if idx >= devices.len() {
        return Err(KernelError::Io);
    }
    let dev = &devices[idx];
    if dev.proto != EGDFProto::Block {
        return Err(KernelError::Io);
    }
    if dev.state != DeviceState::Ready {
        return Err(KernelError::Busy);
    }
    dev.block.clone().ok_or(KernelError::NotSupported)
}
