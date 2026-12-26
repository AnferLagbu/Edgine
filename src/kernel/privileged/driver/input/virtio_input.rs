//! aarch64 `virtio-input` 输入驱动 (QEMU virt virtio-mmio).
//!
//! 最小事件转发路径: 探测 `virtio-mmio` 槽位中的设备 ID 18 (`virtio-input`),
//! 通过设备配置空间区分键盘/鼠标能力, 为 eventq(vq0) 预填 8 个 8 字节接收
//! 缓冲区, 在 GIC SPI 中断里把 `{type, code, value}` 原样转发到 evdev 输入核心。
//!
//! 与 x86_64 PS/2 路径共用同一 `evdev` sink 与 `/dev/input/eventN` 语义:
//! - 键盘设备: 注册 `edgine-virtio-keyboard` (`BUS_VIRTIO`), 能力为键盘键码表;
//! - 鼠标设备: 注册 `edgine-virtio-mouse` (`BUS_VIRTIO`), 能力为鼠标按键 + `REL_X`/`REL_Y`。
//!
//! QEMU virt 槽位 i 的 virtio-mmio SPI 号为 16+i (GIC INTID = 32+16+i = 48+i),
//! 与 functions virtio-net 的既有硬编码口径一致; 仅面向 QEMU virt 平台。

use super::capabilities::{KEYBOARD_KEYS, MOUSE_BUTTONS, MOUSE_RELS};
use super::evdev;
use crate::klog_info;
use crate::klog_warn;
use crate::privileged::driver::virtio::queue::{DmaBuffer, VQ_SIZE, VirtQueue};
use crate::privileged::driver::virtio::{
    VIRTIO_F_VERSION_1, VIRTIO_MMIO_BASE, VIRTIO_MMIO_MAX_DEVICES, VIRTIO_MMIO_STRIDE,
    VirtioMmioDevice,
};
use crate::privileged::sync::IrqSpinLock;
use edgine_abi::input::{BUS_VIRTIO, EV_KEY, EV_REL, KEY_A, REL_X};

/// `VirtIO` 输入设备 ID.
const VIRTIO_ID_INPUT: u32 = 18;

/// `virtio-input` 配置空间 `select` 字段偏移 (相对 MMIO 0x100).
const CFG_SELECT: usize = 0;
/// `virtio-input` 配置空间 `subsel` 字段偏移.
const CFG_SUBSEL: usize = 1;
/// `virtio-input` 配置空间 `size` 字段偏移.
const CFG_SIZE: usize = 2;
/// `virtio-input` 配置空间数据区偏移 (`string` / `bitmap` / `value`).
const CFG_DATA: usize = 8;

/// 配置选择: 事件类型支持位图.
const VIRTIO_INPUT_CFG_EV_BITS: u8 = 0x11;

/// eventq 槽位数 (每槽一个 8 字节 `virtio_input_event`).
const EVENT_SLOTS: usize = 8;
/// `virtio_input_event` 大小: type(u16) + code(u16) + value(u32).
const EVENT_SIZE: u32 = 8;
/// 缓冲区内的槽位步长 (与 `EVENT_SIZE` 同值, 供下标运算使用).
const EVENT_STRIDE: usize = 8;
/// 每槽 8 字节, 8 槽共 64 字节 (一页 DMA 缓冲区足够).
const EVENT_BUF_BYTES: usize = EVENT_SLOTS * EVENT_STRIDE;

/// 运行中的 virtio-input 设备 (持队列、事件缓冲与 evdev 设备号).
struct VirtioInput {
    device: VirtioMmioDevice,
    queue: VirtQueue,
    buffers: DmaBuffer,
    evdev_id: u8,
}

impl VirtioInput {
    /// 消费 eventq 中所有已用描述符并把事件转发到 evdev 核心, 随后补回缓冲区.
    fn drain_events(&mut self) {
        // 先读并清中断状态 (MMIO 规范要求); 末尾再清一次避免补队列后的残留位.
        self.device.ack_interrupt();
        let mut processed = false;
        while let Some((head, len)) = self.queue.pop_used() {
            processed = true;
            let slot = usize::from(head);
            if slot < EVENT_SLOTS && len >= EVENT_SIZE {
                let off = slot * EVENT_STRIDE;
                let ev_type = u16::from_le_bytes([
                    self.buffers.read_byte(off),
                    self.buffers.read_byte(off + 1),
                ]);
                let code = u16::from_le_bytes([
                    self.buffers.read_byte(off + 2),
                    self.buffers.read_byte(off + 3),
                ]);
                let value = u32::from_le_bytes([
                    self.buffers.read_byte(off + 4),
                    self.buffers.read_byte(off + 5),
                    self.buffers.read_byte(off + 6),
                    self.buffers.read_byte(off + 7),
                ]);
                evdev::emit(self.evdev_id, ev_type, code, value.cast_signed());
            }
            // 归还描述符并立即重新挂上同一槽位缓冲区 (eventq 持续可接收).
            self.queue.reclaim_desc(head);
            let desc = self.queue.prepare_desc(
                self.buffers.phys_addr() + u64::from(head) * u64::from(EVENT_SIZE),
                EVENT_SIZE,
                true,
            );
            if desc != 0xFFFF {
                self.queue.submit(desc);
            }
        }
        if processed {
            self.queue.commit_and_kick();
            self.device.notify_queue(0);
        }
        self.device.ack_interrupt();
    }
}

/// 键盘与鼠标各最多一个 virtio-input 实例 (独立静态便于无参 `fn()` IRQ 入口).
static VIRTIO_KEYBOARD: IrqSpinLock<Option<VirtioInput>> = IrqSpinLock::new(None);
static VIRTIO_MOUSE: IrqSpinLock<Option<VirtioInput>> = IrqSpinLock::new(None);

/// 目标槽是否已被占用 (直接以静态锁名为接收者, 供静态锁序审计归类).
fn slot_occupied(is_mouse: bool) -> bool {
    if is_mouse {
        VIRTIO_MOUSE.lock().is_some()
    } else {
        VIRTIO_KEYBOARD.lock().is_some()
    }
}

/// 存入设备运行态; 槽已被占用时原样返回 `runtime`.
fn slot_store(is_mouse: bool, runtime: VirtioInput) -> Option<VirtioInput> {
    if is_mouse {
        let mut guard = VIRTIO_MOUSE.lock();
        if guard.is_some() {
            return Some(runtime);
        }
        *guard = Some(runtime);
    } else {
        let mut guard = VIRTIO_KEYBOARD.lock();
        if guard.is_some() {
            return Some(runtime);
        }
        *guard = Some(runtime);
    }
    None
}

/// 清空目标槽.
fn slot_clear(is_mouse: bool) {
    if is_mouse {
        *VIRTIO_MOUSE.lock() = None;
    } else {
        *VIRTIO_KEYBOARD.lock() = None;
    }
}

/// 通知目标设备的 eventq 已就绪.
fn slot_notify(is_mouse: bool) {
    if is_mouse {
        if let Some(ref mut dev) = *VIRTIO_MOUSE.lock() {
            dev.device.notify_queue(0);
        }
    } else if let Some(ref mut dev) = *VIRTIO_KEYBOARD.lock() {
        dev.device.notify_queue(0);
    }
}

/// 键盘 SPI 中断处理程序.
fn virtio_keyboard_irq() {
    if let Some(mut guard) = VIRTIO_KEYBOARD.try_lock()
        && let Some(ref mut dev) = *guard
    {
        dev.drain_events();
    }
}

/// 鼠标 SPI 中断处理程序.
fn virtio_mouse_irq() {
    if let Some(mut guard) = VIRTIO_MOUSE.try_lock()
        && let Some(ref mut dev) = *guard
    {
        dev.drain_events();
    }
}

/// 写配置空间 `select`/`subsel` 并读取能力位图指定 code 是否置位.
fn config_bit_set(device: &VirtioMmioDevice, select: u8, subsel: u8, code: u16) -> bool {
    device.iomem.write_u8(0x100 + CFG_SELECT, select);
    device.iomem.write_u8(0x100 + CFG_SUBSEL, subsel);
    let size = usize::from(device.iomem.read_u8(0x100 + CFG_SIZE));
    let byte_idx = usize::from(code / 8);
    if byte_idx >= size || byte_idx >= 128 {
        return false;
    }
    let byte = device.iomem.read_u8(0x100 + CFG_DATA + byte_idx);
    (byte & (1u8 << (code % 8))) != 0
}

/// 按 legacy/modern 差异配置 eventq 并返回队列对象.
fn setup_eventq(device: &mut VirtioMmioDevice, is_legacy: bool) -> Option<VirtQueue> {
    device.select_queue(0);
    let max_num = device.queue_num_max();
    let num = if is_legacy {
        // legacy 无 QueueNum 协商, 必须使用设备上限以对齐 vring 布局.
        crate::privileged::glue::low_u16_from_u32(max_num)
    } else {
        VQ_SIZE.min(crate::privileged::glue::low_u16_from_u32(max_num))
    };
    let queue = VirtQueue::new(is_legacy, num)?;
    device.select_queue(0);
    if is_legacy {
        device.set_queue_num(num);
        device.set_queue_align(4096);
        device.setup_queue_legacy(queue.desc_paddr());
    } else {
        device.set_queue_num(num);
        device.setup_queue_addrs(queue.desc_paddr(), queue.avail_paddr(), queue.used_paddr());
        device.set_queue_ready();
    }
    Some(queue)
}

/// 键盘/鼠标对应的 evdev 设备名.
fn device_name(is_mouse: bool) -> &'static str {
    if is_mouse {
        "edgine-virtio-mouse"
    } else {
        "edgine-virtio-keyboard"
    }
}

/// 按键盘/鼠标选择能力表并注册 evdev 设备.
fn register_evdev(is_mouse: bool) -> Option<u8> {
    let name = device_name(is_mouse);
    let (product, keys, rels): (u16, &'static [u16], &'static [u16]) = if is_mouse {
        (0x1052, MOUSE_BUTTONS, MOUSE_RELS)
    } else {
        (0x1051, KEYBOARD_KEYS, &[])
    };
    evdev::register_device(name, BUS_VIRTIO, 0x1af4, product, 0x0001, keys, rels)
}

/// 预填全部接收描述符并发布 avail 环.
fn prefill_eventq(queue: &mut VirtQueue, buffers: &DmaBuffer) -> bool {
    for slot_idx in 0..EVENT_SLOTS {
        let head = queue.prepare_desc(
            buffers.phys_addr() + (slot_idx as u64) * u64::from(EVENT_SIZE),
            EVENT_SIZE,
            true,
        );
        if head == 0xFFFF {
            klog_warn!(Driver, "virtio-input: prepare_desc failed");
            return false;
        }
        if usize::from(head) != slot_idx {
            klog_warn!(Driver, "virtio-input: unexpected desc head {}", head);
            return false;
        }
        queue.submit(head);
    }
    queue.commit_and_kick();
    true
}

/// 初始化一个 virtio-input 设备: 传输层协商 + eventq 预填 + evdev 注册.
///
/// `is_mouse` 为 true 时挂鼠标全局槽与鼠标 IRQ 入口, 否则挂键盘槽.
fn setup_device(mut device: VirtioMmioDevice, slot: u32, is_mouse: bool) -> bool {
    if slot_occupied(is_mouse) {
        return false;
    }

    // 1) 传输层状态机 (legacy 不协商 VERSION_1; modern 协商 VERSION_1).
    device.reset();
    device.ack();
    device.set_driver();
    let dev_features = device.device_features();
    let is_legacy = device.is_legacy();
    if is_legacy {
        device.set_driver_features(0);
    } else {
        device.set_driver_features(VIRTIO_F_VERSION_1 & dev_features);
    }
    if !device.features_ok() {
        klog_warn!(
            Driver,
            "virtio-input: FEATURES_OK rejected at {:#x}",
            device.mmio_base()
        );
        return false;
    }
    if is_legacy {
        device.set_guest_page_size(4096);
    }

    // 2) eventq (vq0) 尺寸与 VirtQueue 分配.
    let Some(mut queue) = setup_eventq(&mut device, is_legacy) else {
        klog_warn!(Driver, "virtio-input: VirtQueue alloc failed");
        return false;
    };

    // 3) evdev 设备注册.
    let Some(evdev_id) = register_evdev(is_mouse) else {
        klog_warn!(Driver, "virtio-input: evdev sink not ready");
        return false;
    };

    // 4) 预填 8 个接收描述符 (device-writable) 并发布 avail 环.
    let Some(buffers) = DmaBuffer::new(EVENT_BUF_BYTES) else {
        klog_warn!(Driver, "virtio-input: event buffer alloc failed");
        return false;
    };
    if !prefill_eventq(&mut queue, &buffers) {
        return false;
    }

    // 5) 设 DRIVER_OK, 存入静态槽, 注册 SPI, 最后 notify 让设备开始投递事件.
    let mmio_base = device.mmio_base();
    device.set_driver_ok();
    let runtime = VirtioInput {
        device,
        queue,
        buffers,
        evdev_id,
    };
    if slot_store(is_mouse, runtime).is_some() {
        return false;
    }
    let intid = 48 + slot;
    let handler: fn() = if is_mouse {
        virtio_mouse_irq
    } else {
        virtio_keyboard_irq
    };
    if let Err(e) = crate::privileged::arch::gic::register_device_spi(intid, handler) {
        klog_warn!(
            Driver,
            "virtio-input: GIC SPI {} register failed: {}",
            intid,
            e
        );
        slot_clear(is_mouse);
        return false;
    }
    slot_notify(is_mouse);
    klog_info!(
        Driver,
        "virtio-input: {} ready at {:#x} (slot={}, legacy={}, intid={})",
        device_name(is_mouse),
        mmio_base,
        slot,
        is_legacy,
        intid
    );
    true
}

/// 探测 virtio-mmio 槽位并初始化发现的 virtio-input 设备.
pub(crate) fn init() {
    let sink_ready = evdev::sink_ready();
    if !sink_ready {
        // functions 输入核心尚未 init 时不探测, 避免设备已 DRIVER_OK 却无承接.
        return;
    }
    for slot in 0..VIRTIO_MMIO_MAX_DEVICES {
        let base = VIRTIO_MMIO_BASE + u64::from(slot) * VIRTIO_MMIO_STRIDE;
        let Some(device) = VirtioMmioDevice::probe(base) else {
            continue;
        };
        if device.device_id() != VIRTIO_ID_INPUT {
            continue;
        }
        let is_mouse = config_bit_set(
            &device,
            VIRTIO_INPUT_CFG_EV_BITS,
            crate::privileged::glue::low_u8_from_u16(EV_REL),
            REL_X,
        );
        if !is_mouse
            && !config_bit_set(
                &device,
                VIRTIO_INPUT_CFG_EV_BITS,
                crate::privileged::glue::low_u8_from_u16(EV_KEY),
                KEY_A,
            )
        {
            klog_warn!(
                Driver,
                "virtio-input: device at {:#x} has neither keyboard nor mouse caps",
                base
            );
            continue;
        }
        let _ = setup_device(device, slot, is_mouse);
    }
}
