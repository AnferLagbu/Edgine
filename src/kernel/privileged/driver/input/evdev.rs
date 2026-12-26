//! 输入驱动 → functions 输入核心的回调契约 (evdev sink).
//!
//! `privileged` 不能反向依赖 `functions`, 因此驱动不直接持有事件队列;
//! `functions::driver::input::init()` 在驱动初始化前注册本 sink, 驱动随后
//! 通过 `register_device` 取得设备号, 通过 `publish_event` 投递原始事件.
//!
//! sink 存储在 `IrqSpinLock` 中, IRQ 上下文可安全读取 (只在锁内复制两个
//! 函数指针, 随后在锁外调用回调; 回调自身只持短临界区, 不睡眠).

use crate::privileged::sync::IrqSpinLock;

/// 驱动注册设备回调: 参数为名称/总线/厂商/产品/版本/按键能力/相对轴能力.
pub type RegisterDeviceFn =
    fn(&'static str, u16, u16, u16, u16, &'static [u16], &'static [u16]) -> Option<u8>;

/// 驱动侧输入回调集合.
#[derive(Clone, Copy)]
pub struct InputSink {
    /// 注册设备并返回设备号; 参数: 名称/总线/厂商/产品/版本/按键能力/相对轴能力.
    pub register_device: RegisterDeviceFn,
    /// 发布一条原始 evdev 事件.
    pub publish_event: fn(u8, u16, u16, i32),
}

/// 全局 sink; `None` = functions 输入核心尚未初始化.
static INPUT_SINK: IrqSpinLock<Option<InputSink>> = IrqSpinLock::new(None);

/// 注册输入 sink (只允许注册一次); 已注册返回 `false`.
pub fn register_input_sink(sink: InputSink) -> bool {
    let mut guard = INPUT_SINK.lock();
    if guard.is_some() {
        return false;
    }
    *guard = Some(sink);
    true
}

/// 取当前 sink 的函数指针副本.
fn current_sink() -> Option<InputSink> {
    *INPUT_SINK.lock()
}

/// 输入核心 sink 是否已注册 (aarch64 virtio-input 探测前置判据).
#[cfg(target_arch = "aarch64")]
pub(crate) fn sink_ready() -> bool {
    current_sink().is_some()
}

/// 驱动初始化时注册输入设备; functions 核心未就绪返回 `None`.
pub(crate) fn register_device(
    name: &'static str,
    bustype: u16,
    vendor: u16,
    product: u16,
    version: u16,
    keys: &'static [u16],
    rels: &'static [u16],
) -> Option<u8> {
    let sink = current_sink()?;
    (sink.register_device)(name, bustype, vendor, product, version, keys, rels)
}

/// 发布单条原始事件 (不做同步).
pub(crate) fn emit(dev_id: u8, ev_type: u16, code: u16, value: i32) {
    if let Some(sink) = current_sink() {
        (sink.publish_event)(dev_id, ev_type, code, value);
    }
}

/// 结束一次同步报告 (供 x86_64 PS/2 驱动一帧多事件后调用).
#[cfg(target_arch = "x86_64")]
pub(crate) fn emit_sync(dev_id: u8) {
    emit(
        dev_id,
        edgine_abi::input::EV_SYN,
        edgine_abi::input::SYN_REPORT,
        0,
    );
}
