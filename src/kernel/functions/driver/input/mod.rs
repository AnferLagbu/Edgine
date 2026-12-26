//! 输入事件核心 — Linux evdev 兼容的 `/dev/input/eventN`.
//!
//! ## 职责
//!
//! - 维持输入设备表 (设备能力、名称、`input_id`) 与每 open 实例的事件队列;
//! - 向 `privileged` 层驱动提供注册/发布回调 (`InputSink`), 驱动只负责硬件
//!   扫描码/报文解释与事件投递;
//! - 提供 `InputEventInode`: `read` (24 字节 `input_event` 流)、`poll`
//!   (有事件可读才就绪)、稳定 `wake_token` 与 evdev `ioctl` 只读子集
//!   (`EVIOCGVERSION/EVIOCGID/EVIOCGNAME/EVIOCGBIT`);
//! - 队列满时丢弃新事件并累计 `dropped`, 不阻塞 IRQ 路径; 每个 open 实例
//!   队列隔离, 一个客户端读走不影响另一个.
//!
//! ## 安全边界
//!
//! 本模块完全安全 Rust (`functions` 层), 不做用户态指针解引用; 用户拷贝统一
//! 经 `privileged::syscall::api::write_struct_to_user` 与
//! `privileged::mm::copy_user::copy_to_user` 完成. 中断上下文只持短临界区
//! `IrqSpinLock`, 锁外调用 `poll_wait::wake_token` 唤醒等待者.

#![deny(unsafe_code)]
#![deny(missing_docs)]

use alloc::sync::Arc;
use edgine_abi::input::{
    EV_KEY, EV_REL, EV_SYN, EVDEV_VERSION, EVIOCGID, EVIOCGVERSION, INPUT_EVENT_SIZE, InputEvent,
    InputId, eviocgbit_request, eviocgname_len,
};

use crate::functions::fs::devfs::{DevKind, register as devfs_register};
use crate::functions::fs::file::PollEvents;
use crate::functions::fs::inode::Inode;
use crate::functions::fs::vfs_types::{
    KernelError, KernelResult, VfsFileType, VfsSeekWhence, VfsStat,
};
use crate::privileged::sync::IrqSpinLock;

/// 可同时注册的输入设备上限.
pub const MAX_INPUT_DEVICES: usize = 8;
/// 单个设备可同时打开的客户端上限.
pub const MAX_SUBSCRIBERS: usize = 8;
/// 每个客户端事件队列容量 (事件条数, 每条 24 字节).
pub const EVENT_QUEUE_CAP: usize = 32;
/// 设备可声明的按键能力上限.
pub const MAX_TRACKED_KEYS: usize = 128;
/// 设备可声明的相对轴能力上限.
pub const MAX_TRACKED_RELS: usize = 8;
/// 设备名称最大字节数 (含结尾 NUL).
pub const MAX_DEVICE_NAME_LEN: usize = 64;
/// 能力位图最大支持字节数 (覆盖 Linux 键码到 0x3ff).
pub const MAX_CAPABILITY_BYTES: usize = 128;

/// 零事件常量 (队列初始化占位).
const ZERO_EVENT: InputEvent = InputEvent {
    time_sec: 0,
    time_usec: 0,
    ev_type: 0,
    code: 0,
    value: 0,
};

/// 单客户端事件环形队列.
#[derive(Clone, Copy)]
struct Subscriber {
    /// open 实例标识 (同设备内单调递增).
    id: u64,
    /// 队头下标.
    head: u16,
    /// 队尾下标.
    tail: u16,
    /// 当前事件条数.
    len: u16,
    /// 因队列满丢弃的新事件累计数.
    dropped: u64,
    /// 事件存储.
    queue: [InputEvent; EVENT_QUEUE_CAP],
}

impl Subscriber {
    const fn new(id: u64) -> Self {
        Self {
            id,
            head: 0,
            tail: 0,
            len: 0,
            dropped: 0,
            queue: [ZERO_EVENT; EVENT_QUEUE_CAP],
        }
    }
}

/// 单个输入设备状态.
#[derive(Clone, Copy)]
struct InputDevice {
    /// 是否已注册且拥有 devfs 节点.
    present: bool,
    /// 设备名 (静态字符串).
    name: &'static str,
    /// 设备身份.
    id: InputId,
    /// 支持的按键/按钮码.
    keys: [u16; MAX_TRACKED_KEYS],
    /// 按键能力数量.
    key_count: u8,
    /// 支持的相对轴码.
    rels: [u16; MAX_TRACKED_RELS],
    /// 相对轴能力数量.
    rel_count: u8,
    /// 下一 open 实例标识.
    next_sub_id: u64,
    /// 每 open 订阅者.
    subscribers: [Option<Subscriber>; MAX_SUBSCRIBERS],
}

impl InputDevice {
    const fn new() -> Self {
        Self {
            present: false,
            name: "",
            id: InputId {
                bustype: 0,
                vendor: 0,
                product: 0,
                version: 0,
            },
            keys: [0; MAX_TRACKED_KEYS],
            key_count: 0,
            rels: [0; MAX_TRACKED_RELS],
            rel_count: 0,
            next_sub_id: 1,
            subscribers: [None; MAX_SUBSCRIBERS],
        }
    }
}

/// 输入设备表与事件发布核心.
struct InputCore {
    devices: [InputDevice; MAX_INPUT_DEVICES],
}

impl InputCore {
    fn register_device(
        &mut self,
        name: &'static str,
        id: InputId,
        keys: &[u16],
        rels: &[u16],
    ) -> Option<u8> {
        if name.len() >= MAX_DEVICE_NAME_LEN {
            return None;
        }
        let slot = self.devices.iter().position(|d| !d.present)?;
        let device = &mut self.devices[slot];
        *device = InputDevice::new();
        device.present = true;
        device.name = name;
        device.id = id;
        let key_count = keys.len().min(MAX_TRACKED_KEYS);
        device.keys[..key_count].copy_from_slice(&keys[..key_count]);
        device.key_count = u8::try_from(key_count).ok()?;
        let rel_count = rels.len().min(MAX_TRACKED_RELS);
        device.rels[..rel_count].copy_from_slice(&rels[..rel_count]);
        device.rel_count = u8::try_from(rel_count).ok()?;
        u8::try_from(slot).ok()
    }

    fn unregister_device(&mut self, dev_id: u8) {
        if let Some(device) = self.devices.get_mut(usize::from(dev_id)) {
            *device = InputDevice::new();
        }
    }

    fn device(&self, dev_id: u8) -> Option<&InputDevice> {
        self.devices
            .get(usize::from(dev_id))
            .filter(|device| device.present)
    }

    fn device_mut(&mut self, dev_id: u8) -> Option<&mut InputDevice> {
        self.devices
            .get_mut(usize::from(dev_id))
            .filter(|device| device.present)
    }

    fn subscribe(&mut self, dev_id: u8) -> Option<(u64, u64)> {
        let device = self.device_mut(dev_id)?;
        let slot = device.subscribers.iter().position(Option::is_none)?;
        let sub_id = device.next_sub_id;
        device.next_sub_id = device.next_sub_id.saturating_add(1);
        device.subscribers[slot] = Some(Subscriber::new(sub_id));
        Some((sub_id, device_token(dev_id)))
    }

    fn unsubscribe(&mut self, dev_id: u8, sub_id: u64) {
        let Some(device) = self.device_mut(dev_id) else {
            return;
        };
        for slot in &mut device.subscribers {
            if let Some(sub) = slot.as_mut()
                && sub.id == sub_id
            {
                *slot = None;
            }
        }
    }

    fn publish(&mut self, dev_id: u8, event: InputEvent) -> bool {
        let Some(device) = self.device_mut(dev_id) else {
            return false;
        };
        let mut enqueued = false;
        for slot in &mut device.subscribers {
            let Some(sub) = slot.as_mut() else {
                continue;
            };
            if usize::from(sub.len) >= EVENT_QUEUE_CAP {
                sub.dropped = sub.dropped.saturating_add(1);
                continue;
            }
            sub.queue[usize::from(sub.tail)] = event;
            sub.tail = (sub.tail + 1) % u16::try_from(EVENT_QUEUE_CAP).unwrap_or(32);
            sub.len += 1;
            enqueued = true;
        }
        enqueued
    }

    fn read_events(&mut self, dev_id: u8, sub_id: u64, out: &mut [u8]) -> KernelResult<usize> {
        if out.len() < INPUT_EVENT_SIZE || !out.len().is_multiple_of(INPUT_EVENT_SIZE) {
            return Err(KernelError::InvalidArgument);
        }
        let device = self.device_mut(dev_id).ok_or(KernelError::NoDevice)?;
        let mut found = false;
        let capacity = out.len() / INPUT_EVENT_SIZE;
        let mut copied = 0usize;
        for slot in &mut device.subscribers {
            if let Some(sub) = slot.as_mut()
                && sub.id == sub_id
            {
                found = true;
                while copied < capacity && sub.len > 0 {
                    let event = sub.queue[usize::from(sub.head)];
                    sub.head = (sub.head + 1) % u16::try_from(EVENT_QUEUE_CAP).unwrap_or(32);
                    sub.len -= 1;
                    let start = copied * INPUT_EVENT_SIZE;
                    if !event.encode(&mut out[start..start + INPUT_EVENT_SIZE]) {
                        return Err(KernelError::InvalidArgument);
                    }
                    copied += 1;
                }
                break;
            }
        }
        if !found {
            return Err(KernelError::NoSuchDeviceOrAddress);
        }
        if copied == 0 {
            return Err(KernelError::WouldBlock);
        }
        Ok(copied * INPUT_EVENT_SIZE)
    }

    fn subscriber_readable(&self, dev_id: u8, sub_id: u64) -> bool {
        let Some(device) = self.device(dev_id) else {
            return false;
        };
        device
            .subscribers
            .iter()
            .flatten()
            .any(|sub| sub.id == sub_id && sub.len > 0)
    }

    /// 测试用: 查询某订阅者因队列满丢弃的事件累计数.
    #[cfg(test)]
    fn dropped_count(&self, dev_id: u8, sub_id: u64) -> Option<u64> {
        let device = self.device(dev_id)?;
        device
            .subscribers
            .iter()
            .flatten()
            .find(|sub| sub.id == sub_id)
            .map(|sub| sub.dropped)
    }
}

/// 全局输入核心.
static INPUT_CORE: IrqSpinLock<InputCore> = IrqSpinLock::new(InputCore {
    devices: [const { InputDevice::new() }; MAX_INPUT_DEVICES],
});

#[cfg(test)]
impl InputCore {
    /// 单测用构造: 与静态初始化保持同一张设备表.
    fn new() -> Self {
        Self {
            devices: [const { InputDevice::new() }; MAX_INPUT_DEVICES],
        }
    }
}

/// 设备级稳定唤醒 token (非 0; 不同设备不同).
#[must_use]
pub const fn device_token(dev_id: u8) -> u64 {
    0x4556_445E_0000_0000 | ((dev_id as u64) + 1)
}

/// 取单调时间并构造事件.
fn make_event(ev_type: u16, code: u16, value: i32) -> InputEvent {
    let ns = crate::privileged::timer::get_uptime_ns();
    let sec = ns / 1_000_000_000;
    let usec = (ns % 1_000_000_000) / 1_000;
    InputEvent {
        time_sec: i64::try_from(sec).unwrap_or(i64::MAX),
        time_usec: i64::try_from(usec).unwrap_or(i64::MAX),
        ev_type,
        code,
        value,
    }
}

/// 向指定设备发布一条事件; 有订阅者入队时唤醒其等待者.
fn publish_raw(dev_id: u8, event: InputEvent) {
    let enqueued = INPUT_CORE.lock().publish(dev_id, event);
    if enqueued {
        crate::privileged::syscall::poll_wait::wake_token(device_token(dev_id));
    }
}

/// 驱动侧发布回调: 发布单条 evdev 事件 (`EV_KEY` / `EV_REL` / `EV_SYN` 等).
pub fn publish_driver_event(dev_id: u8, ev_type: u16, code: u16, value: i32) {
    publish_raw(dev_id, make_event(ev_type, code, value));
}

/// 驱动侧注册回调: 分配设备号并创建 `/dev/input/eventN` 节点.
fn register_driver_device(
    name: &'static str,
    bustype: u16,
    vendor: u16,
    product: u16,
    version: u16,
    keys: &[u16],
    rels: &[u16],
) -> Option<u8> {
    let id = InputId {
        bustype,
        vendor,
        product,
        version,
    };
    let dev_id = INPUT_CORE.lock().register_device(name, id, keys, rels)?;
    let node_name = alloc::format!("input/event{dev_id}");
    if devfs_register(&node_name, DevKind::Input).is_err() {
        INPUT_CORE.lock().unregister_device(dev_id);
        return None;
    }
    Some(dev_id)
}

/// 输入核心初始化 — 必须在 `privileged::driver::init_all()` 之前调用.
///
/// 注册 `privileged` 驱动侧 sink 回调与 devfs 的 `input` 目录项. 若 devfs 已
/// 有 `input` 项 (重复初始化), 忽略 `AlreadyExists`.
pub fn init() {
    if let Err(err) = devfs_register("input", DevKind::InputDir)
        && err != KernelError::AlreadyExists
    {
        crate::privileged::klog_warn!(
            Driver,
            "input core: /dev/input register failed: {}",
            err.as_i32()
        );
    }
    let sink = crate::privileged::driver::input::InputSink {
        register_device: register_driver_device,
        publish_event: publish_driver_event,
    };
    if !crate::privileged::driver::input::register_input_sink(sink) {
        crate::privileged::klog_warn!(Driver, "input core: sink 已注册, 跳过重复初始化");
    }
}

/// 设备是否存在 (打开/stat `/dev/input/eventN` 用).
#[must_use]
pub fn device_exists(dev_id: u8) -> bool {
    INPUT_CORE.lock().device(dev_id).is_some()
}

/// 打开 `/dev/input/eventN` 的 Inode; 设备不存在返回 `None`.
#[must_use]
pub fn open_event_inode(dev_id: u8, mount_idx: u32) -> Option<Arc<dyn Inode>> {
    let (sub_id, token) = INPUT_CORE.lock().subscribe(dev_id)?;
    Some(Arc::new(InputEventInode {
        dev_id,
        sub_id,
        token,
        mount_idx,
    }))
}

/// 构造 `/dev/input/eventN` 的 `stat` 结果 (设备不存在返回 `None`).
#[must_use]
pub fn event_stat(dev_id: u8, mount_idx: u32) -> Option<VfsStat> {
    if !device_exists(dev_id) {
        return None;
    }
    let _ = mount_idx;
    Some(VfsStat {
        node_id: 0x1000 + u32::from(dev_id),
        mode: 0o20666,
        file_type: VfsFileType::Dev.as_u8(),
        perm: 0o666,
        ..VfsStat::default()
    })
}

/// `/dev/input/eventN` 的 Inode 实现.
struct InputEventInode {
    /// 设备号.
    dev_id: u8,
    /// 本 open 实例标识.
    sub_id: u64,
    /// 设备级稳定唤醒 token.
    token: u64,
    /// 挂载点索引.
    mount_idx: u32,
}

impl Drop for InputEventInode {
    fn drop(&mut self) {
        INPUT_CORE.lock().unsubscribe(self.dev_id, self.sub_id);
    }
}

/// 设备能力快照 (ioctl 用; 避免持锁做用户拷贝).
struct DeviceSnapshot {
    name: &'static str,
    id: InputId,
    keys: [u16; MAX_TRACKED_KEYS],
    key_count: u8,
    rels: [u16; MAX_TRACKED_RELS],
    rel_count: u8,
}

fn snapshot_device(dev_id: u8) -> Option<DeviceSnapshot> {
    let core = INPUT_CORE.lock();
    let device = core.device(dev_id)?;
    Some(DeviceSnapshot {
        name: device.name,
        id: device.id,
        keys: device.keys,
        key_count: device.key_count,
        rels: device.rels,
        rel_count: device.rel_count,
    })
}

/// 在能力位图中置位事件码.
fn set_cap_bit(bits: &mut [u8; MAX_CAPABILITY_BYTES], code: u16) {
    let index = usize::from(code / 8);
    if index < bits.len() {
        bits[index] |= 1u8 << (code % 8);
    }
}

/// 填充某类事件的能力位图 (`EVIOCGBIT(ev, len)`).
fn fill_capability_bits(snapshot: &DeviceSnapshot, ev: u32, bits: &mut [u8; MAX_CAPABILITY_BYTES]) {
    bits.fill(0);
    match ev {
        0 => {
            set_cap_bit(bits, EV_SYN);
            if snapshot.key_count > 0 {
                set_cap_bit(bits, EV_KEY);
            }
            if snapshot.rel_count > 0 {
                set_cap_bit(bits, EV_REL);
            }
        }
        x if x == u32::from(EV_KEY) => {
            for &code in &snapshot.keys[..usize::from(snapshot.key_count)] {
                set_cap_bit(bits, code);
            }
        }
        x if x == u32::from(EV_REL) => {
            for &code in &snapshot.rels[..usize::from(snapshot.rel_count)] {
                set_cap_bit(bits, code);
            }
        }
        x if x == u32::from(EV_SYN) => {
            set_cap_bit(bits, 0);
        }
        _ => {}
    }
}

/// 把字节切片写到用户缓冲; 失败折叠为 `Fault`.
fn write_user_bytes(addr: u64, src: &[u8]) -> KernelResult<()> {
    let written = crate::privileged::mm::copy_user::copy_to_user(addr, src, src.len())?;
    if written != src.len() {
        return Err(KernelError::Fault);
    }
    Ok(())
}

impl InputEventInode {
    /// 处理 evdev 只读 ioctl.
    fn handle_ioctl(&self, cmd: u32, arg: usize, _pwm: u64) -> KernelResult<usize> {
        let snapshot = snapshot_device(self.dev_id).ok_or(KernelError::NoDevice)?;
        let user_addr = crate::functions::intcast::u64_from_usize(arg);
        if cmd == EVIOCGVERSION {
            let version: i32 = EVDEV_VERSION;
            if !crate::privileged::syscall::api::write_struct_to_user(user_addr, &version) {
                return Err(KernelError::Fault);
            }
            return Ok(0);
        }
        if cmd == EVIOCGID {
            if !crate::privileged::syscall::api::write_struct_to_user(user_addr, &snapshot.id) {
                return Err(KernelError::Fault);
            }
            return Ok(0);
        }
        if let Some(len) = eviocgname_len(cmd) {
            if len == 0 || arg == 0 {
                return Err(KernelError::InvalidArgument);
            }
            let name_bytes = snapshot.name.as_bytes();
            let limit = usize::try_from(len).unwrap_or(usize::MAX);
            let copy_len = name_bytes.len().min(limit.saturating_sub(1));
            let mut buf = [0u8; MAX_DEVICE_NAME_LEN];
            let usable = copy_len.min(MAX_DEVICE_NAME_LEN - 1);
            buf[..usable].copy_from_slice(&name_bytes[..usable]);
            buf[usable] = 0;
            let total = usable + 1;
            write_user_bytes(user_addr, &buf[..total])?;
            return Ok(total);
        }
        if let Some((ev, len)) = eviocgbit_request(cmd) {
            if len == 0 || arg == 0 {
                return Err(KernelError::InvalidArgument);
            }
            let mut bits = [0u8; MAX_CAPABILITY_BYTES];
            fill_capability_bits(&snapshot, ev, &mut bits);
            let total = usize::try_from(len).unwrap_or(usize::MAX);
            let first = total.min(MAX_CAPABILITY_BYTES);
            if first > 0 {
                write_user_bytes(user_addr, &bits[..first])?;
            }
            let mut offset = first;
            let zeros = [0u8; MAX_CAPABILITY_BYTES];
            while offset < total {
                let chunk = (total - offset).min(zeros.len());
                let addr = user_addr
                    .checked_add(u64_from_usize(offset))
                    .ok_or(KernelError::InvalidArgument)?;
                write_user_bytes(addr, &zeros[..chunk])?;
                offset += chunk;
            }
            return Ok(total);
        }
        Err(KernelError::NotSupported)
    }
}

fn u64_from_usize(value: usize) -> u64 {
    crate::functions::intcast::u64_from_usize(value)
}

impl Inode for InputEventInode {
    fn read(&self, _offset: u64, buf: &mut [u8], _pwm: u64) -> KernelResult<usize> {
        INPUT_CORE.lock().read_events(self.dev_id, self.sub_id, buf)
    }

    fn write(&self, _offset: u64, _buf: &[u8], _pwm: u64) -> KernelResult<usize> {
        Err(KernelError::InvalidArgument)
    }

    fn stat(&self, _pwm: u64) -> KernelResult<VfsStat> {
        event_stat(self.dev_id, self.mount_idx).ok_or(KernelError::NoDevice)
    }

    fn truncate(&self, _size: u64, _pwm: u64) -> KernelResult<()> {
        Err(KernelError::NotSupported)
    }

    fn seek(
        &self,
        _offset: i64,
        _whence: VfsSeekWhence,
        _current_offset: u64,
    ) -> KernelResult<u64> {
        Err(KernelError::IllegalSeek)
    }

    fn is_dir(&self) -> bool {
        false
    }

    fn io_control(&self, cmd: u32, arg: usize, pwm: u64) -> KernelResult<usize> {
        self.handle_ioctl(cmd, arg, pwm)
    }

    fn node_id(&self) -> u32 {
        0x1000 + u32::from(self.dev_id)
    }

    fn mount_idx(&self) -> u32 {
        self.mount_idx
    }

    fn poll_events(&self, requested: PollEvents) -> PollEvents {
        if requested.contains(PollEvents::IN)
            && INPUT_CORE
                .lock()
                .subscriber_readable(self.dev_id, self.sub_id)
        {
            PollEvents::IN
        } else {
            PollEvents::empty()
        }
    }

    fn wake_token(&self) -> u64 {
        self.token
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_size_matches_linux_64bit_layout() {
        assert_eq!(core::mem::size_of::<InputEvent>(), INPUT_EVENT_SIZE);
        assert_eq!(core::mem::size_of::<InputId>(), 8);
        let event = InputEvent {
            time_sec: 7,
            time_usec: 11,
            ev_type: EV_KEY,
            code: 30,
            value: 1,
        };
        let mut raw = [0u8; INPUT_EVENT_SIZE];
        assert!(event.encode(&mut raw));
        assert_eq!(InputEvent::decode(&raw), Some(event));
    }

    #[test]
    fn core_queue_isolation_and_drop_count() {
        let mut core = InputCore::new();
        let keys = [edgine_abi::input::KEY_A, edgine_abi::input::KEY_B];
        let dev_id = edgine_abi::input::InputId {
            bustype: edgine_abi::input::BUS_I8042,
            vendor: 1,
            product: 2,
            version: 1,
        };
        let id = core
            .register_device("test-kbd", dev_id, &keys, &[])
            .expect("register");
        let (sub_a, token_a) = core.subscribe(id).expect("sub a");
        let (sub_b, _) = core.subscribe(id).expect("sub b");
        assert_ne!(token_a, 0);
        for n in 0..(EVENT_QUEUE_CAP + 3) {
            let event = InputEvent {
                time_sec: 0,
                time_usec: 0,
                ev_type: EV_KEY,
                code: 30,
                value: i32::try_from(n).unwrap_or(0),
            };
            core.publish(id, event);
        }
        assert_eq!(core.dropped_count(id, sub_a), Some(3));
        let mut raw = [0u8; INPUT_EVENT_SIZE * 2];
        let got = core.read_events(id, sub_a, &mut raw).expect("read");
        assert_eq!(got, INPUT_EVENT_SIZE * 2);
        let first = InputEvent::decode(&raw[..INPUT_EVENT_SIZE]).expect("decode");
        assert_eq!(first.value, 0);
        let second = InputEvent::decode(&raw[INPUT_EVENT_SIZE..]).expect("decode");
        assert_eq!(second.value, 1);
        let mut small = [0u8; INPUT_EVENT_SIZE - 1];
        assert_eq!(
            core.read_events(id, sub_a, &mut small).unwrap_err(),
            KernelError::InvalidArgument
        );
        let mut one = [0u8; INPUT_EVENT_SIZE];
        assert!(core.read_events(id, sub_b, &mut one).is_ok());
        core.unsubscribe(id, sub_a);
        assert!(!core.subscriber_readable(id, sub_a));
        assert!(core.subscriber_readable(id, sub_b));
    }

    #[test]
    fn capability_bitmap_contains_declared_codes() {
        let mut keys = [0u16; MAX_TRACKED_KEYS];
        keys[0] = edgine_abi::input::KEY_A;
        keys[1] = edgine_abi::input::BTN_LEFT;
        let mut rels = [0u16; MAX_TRACKED_RELS];
        rels[0] = edgine_abi::input::REL_X;
        let snapshot = DeviceSnapshot {
            name: "kbd",
            id: InputId {
                bustype: edgine_abi::input::BUS_I8042,
                vendor: 1,
                product: 2,
                version: 3,
            },
            keys,
            key_count: 2,
            rels,
            rel_count: 1,
        };
        let mut bits = [0u8; MAX_CAPABILITY_BYTES];
        fill_capability_bits(&snapshot, u32::from(EV_KEY), &mut bits);
        let key_a = usize::from(edgine_abi::input::KEY_A);
        assert_ne!(bits[key_a / 8] & (1u8 << (key_a % 8)), 0);
        let btn_left = usize::from(edgine_abi::input::BTN_LEFT);
        assert_ne!(bits[btn_left / 8] & (1u8 << (btn_left % 8)), 0);
        fill_capability_bits(&snapshot, 0, &mut bits);
        assert_ne!(bits[0] & (1u8 << EV_SYN), 0);
        assert_ne!(bits[0] & (1u8 << EV_KEY), 0);
        assert_ne!(bits[0] & (1u8 << EV_REL), 0);
    }
}
