//! 模块 `driver`。

use super::registry::{EGDF_DEVICES, NEXT_DEVICE_ID, attach_devtree_node, notify_last_registered};
use super::{Box, DeviceState, Driver, EGDFDevice, EGDFOps, EGDFProto, Ordering};

// ── Driver trait 集成 ──

pub(super) struct DriverObject {
    ptr: *mut dyn Driver,
}

impl Drop for DriverObject {
    fn drop(&mut self) {
        // SAFETY: `self.ptr` 来自 `egdf_register_driver` 的 `Box::into_raw(Box<dyn Driver>)`,
        // DriverObject 持有其所有权; 本 Drop 是该指针唯一的 `Box::from_raw` 归还点.
        unsafe {
            drop(Box::from_raw(self.ptr));
        }
    }
}

/// 注册由 EGDF 持有所有权的 `Driver` 设备 (自动调用其 `init`), 返回设备 id.
pub fn egdf_register_driver(
    name: &'static str,
    proto: EGDFProto,
    io_base: Option<u64>,
    irq: Option<u8>,
    mut driver: Box<dyn Driver>,
) -> u32 {
    let state = match driver.init() {
        Ok(()) => DeviceState::Ready,
        Err(e) => {
            crate::klog_warn!(Driver, "EGDF driver '{}' init failed: {}", name, e);
            DeviceState::Failed
        }
    };
    let raw = Box::into_raw(driver);
    let obj = Box::new(DriverObject { ptr: raw });
    let obj_ptr = Box::into_raw(obj).cast::<u8>();
    let id = NEXT_DEVICE_ID.fetch_add(1, Ordering::Relaxed);
    let dev = EGDFDevice {
        id,
        name,
        proto,
        state,
        io_base,
        irq,
        driver_data: obj_ptr,
        driver_owned: true,
        ops: None,
        block: None,
    };
    {
        let mut devices = EGDF_DEVICES.lock();
        devices.push(dev);
    }
    notify_last_registered();
    attach_devtree_node(name, proto, id, io_base, irq, state);
    id
}

/// 注册带 Driver trait 和 I/O 操作表的设备
pub fn egdf_register_driver_with_ops(
    name: &'static str,
    proto: EGDFProto,
    io_base: Option<u64>,
    irq: Option<u8>,
    mut driver: Box<dyn Driver>,
    ops: EGDFOps,
) -> u32 {
    let state = match driver.init() {
        Ok(()) => DeviceState::Ready,
        Err(e) => {
            crate::klog_warn!(Driver, "EGDF driver '{}' init failed: {}", name, e);
            DeviceState::Failed
        }
    };
    let raw = Box::into_raw(driver);
    let obj = Box::new(DriverObject { ptr: raw });
    let obj_ptr = Box::into_raw(obj).cast::<u8>();
    let id = NEXT_DEVICE_ID.fetch_add(1, Ordering::Relaxed);
    let dev = EGDFDevice {
        id,
        name,
        proto,
        state,
        io_base,
        irq,
        driver_data: obj_ptr,
        driver_owned: true,
        ops: Some(ops),
        block: None,
    };
    {
        let mut devices = EGDF_DEVICES.lock();
        devices.push(dev);
    }
    notify_last_registered();
    attach_devtree_node(name, proto, id, io_base, irq, state);
    id
}

pub(super) fn driver_from_obj<'a>(ptr: *mut u8) -> &'a mut dyn Driver {
    // SAFETY: ptr 来自 `EGDF_DEVICES` 中 `driver_owned=true` 条目的 `driver_data`,
    // 由 egdf_register_driver 以 `Box::into_raw(Box<DriverObject>)` 生成; 本处把它重建为
    // &mut DriverObject (独占借用, 非只读), 且调用发生在 EGDF_DEVICES 锁内, 无第二个借用.
    let obj: &mut DriverObject = unsafe { &mut *(ptr as usize as *mut DriverObject) };
    // SAFETY: obj.ptr 指向 `Box<dyn Driver>` 的 trait object, 由 DriverObject 持有所有权;
    // 返回 &mut dyn Driver 供 init/shutdown 独占调用, 生命周期绑定 &mut DriverObject.
    unsafe { &mut *obj.ptr }
}

/// 初始化所有未初始化且由 EGDF 自持的驱动设备, 并注册进程退出清理回调.
pub fn egdf_init_all() {
    // DP-3b: 注册 EGDF IRQ softirq 投递处理器。必须在任何用户态驱动 bind
    // 之前完成；即使提前到达的中断只会留下 pending 位，也不会误投递。
    crate::privileged::egdf::user_driver::egdf_irq_init();

    // 注册进程退出清理回调, 解耦 proc→egdf 依赖
    // SAFETY: egdf_process_cleanup 是 'static 函数指针, 在内核运行期间始终有效.
    unsafe {
        crate::privileged::process_cleanup::register_process_cleanup(
            crate::privileged::egdf::user_driver::egdf_process_cleanup,
        );
    }

    let mut devices = EGDF_DEVICES.lock();
    for dev in devices.iter_mut() {
        if dev.state == DeviceState::Uninit && dev.driver_owned && !dev.driver_data.is_null() {
            let name = dev.name;
            let driver = driver_from_obj(dev.driver_data);
            match driver.init() {
                Ok(()) => dev.state = DeviceState::Ready,
                Err(e) => {
                    crate::klog_warn!(Driver, "EGDF driver '{}' init failed: {}", name, e);
                    dev.state = DeviceState::Failed;
                }
            }
        }
    }
}

/// 关闭所有就绪且由 EGDF 自持的驱动设备 (调用 `shutdown` 并释放驱动对象).
pub fn egdf_shutdown_all() {
    let mut devices = EGDF_DEVICES.lock();
    for dev in devices.iter_mut() {
        if dev.state == DeviceState::Ready && dev.driver_owned && !dev.driver_data.is_null() {
            {
                let driver = driver_from_obj(dev.driver_data);
                let _ = driver.shutdown();
            }
            dev.state = DeviceState::Failed;
            // SAFETY: `dev.driver_owned` 为真, 保证 `driver_data` 由
            // `egdf_register_driver*` 经 `Box::into_raw(DriverObject)` 写入,
            // 类型一致且归 EGDF 所有; 非空已由上方条件校验。
            unsafe {
                drop(Box::from_raw(dev.driver_data as usize as *mut DriverObject));
            }
            dev.driver_data = core::ptr::null_mut();
        }
    }
}
