//! Linux evdev 输入事件 ABI 常量与结构布局.
//!
//! 值域基准: Linux `x86_64/aarch64` 通用 `<linux/input.h>` 与
//! `<linux/input-event-codes.h>`. `struct input_event` 在 64 位 Linux 上
//! 固定为 24 字节: 两个 `i64` 时间戳 + `u16 type` + `u16 code` + `i32 value`.
//!
//! 本模块只定义跨层共享的数值与只读结构布局, 不含策略逻辑.

/// `struct input_event` 的字节长度 (64 位 Linux 布局).
pub const INPUT_EVENT_SIZE: usize = 24;

/// evdev 协议版本 (`EVIOCGVERSION` 返回值).
pub const EVDEV_VERSION: i32 = 0x0001_0001;

/// 同步事件类型.
pub const EV_SYN: u16 = 0x00;
/// 按键/按钮事件类型.
pub const EV_KEY: u16 = 0x01;
/// 相对位移事件类型.
pub const EV_REL: u16 = 0x02;

/// 同步报告结束事件码.
pub const SYN_REPORT: u16 = 0x00;

/// 相对 X 轴.
pub const REL_X: u16 = 0x00;
/// 相对 Y 轴.
pub const REL_Y: u16 = 0x01;
/// 相对滚轮.
pub const REL_WHEEL: u16 = 0x08;

/// PS/2 i8042 总线类型.
pub const BUS_I8042: u16 = 0x11;
/// virtio 总线类型.
pub const BUS_VIRTIO: u16 = 0x06;
/// USB 总线类型.
pub const BUS_USB: u16 = 0x03;

macro_rules! define_key_codes {
    ($($name:ident = $value:expr),* $(,)?) => {
        $(
            #[doc = concat!("Linux evdev 键码 `", stringify!($name), "`.")]
            pub const $name: u16 = $value;
        )*
    };
}

define_key_codes! {
    KEY_ESC = 1,
    KEY_1 = 2,
    KEY_2 = 3,
    KEY_3 = 4,
    KEY_4 = 5,
    KEY_5 = 6,
    KEY_6 = 7,
    KEY_7 = 8,
    KEY_8 = 9,
    KEY_9 = 10,
    KEY_0 = 11,
    KEY_MINUS = 12,
    KEY_EQUAL = 13,
    KEY_BACKSPACE = 14,
    KEY_TAB = 15,
    KEY_Q = 16,
    KEY_W = 17,
    KEY_E = 18,
    KEY_R = 19,
    KEY_T = 20,
    KEY_Y = 21,
    KEY_U = 22,
    KEY_I = 23,
    KEY_O = 24,
    KEY_P = 25,
    KEY_LEFTBRACE = 26,
    KEY_RIGHTBRACE = 27,
    KEY_ENTER = 28,
    KEY_LEFTCTRL = 29,
    KEY_A = 30,
    KEY_S = 31,
    KEY_D = 32,
    KEY_F = 33,
    KEY_G = 34,
    KEY_H = 35,
    KEY_J = 36,
    KEY_K = 37,
    KEY_L = 38,
    KEY_SEMICOLON = 39,
    KEY_APOSTROPHE = 40,
    KEY_GRAVE = 41,
    KEY_LEFTSHIFT = 42,
    KEY_BACKSLASH = 43,
    KEY_Z = 44,
    KEY_X = 45,
    KEY_C = 46,
    KEY_V = 47,
    KEY_B = 48,
    KEY_N = 49,
    KEY_M = 50,
    KEY_COMMA = 51,
    KEY_DOT = 52,
    KEY_SLASH = 53,
    KEY_RIGHTSHIFT = 54,
    KEY_KPASTERISK = 55,
    KEY_LEFTALT = 56,
    KEY_SPACE = 57,
    KEY_CAPSLOCK = 58,
    KEY_F1 = 59,
    KEY_F2 = 60,
    KEY_F3 = 61,
    KEY_F4 = 62,
    KEY_F5 = 63,
    KEY_F6 = 64,
    KEY_F7 = 65,
    KEY_F8 = 66,
    KEY_F9 = 67,
    KEY_F10 = 68,
    KEY_NUMLOCK = 69,
    KEY_SCROLLLOCK = 70,
    KEY_KP7 = 71,
    KEY_KP8 = 72,
    KEY_KP9 = 73,
    KEY_KPMINUS = 74,
    KEY_KP4 = 75,
    KEY_KP5 = 76,
    KEY_KP6 = 77,
    KEY_KPPLUS = 78,
    KEY_KP1 = 79,
    KEY_KP2 = 80,
    KEY_KP3 = 81,
    KEY_KP0 = 82,
    KEY_KPDOT = 83,
    KEY_F11 = 87,
    KEY_F12 = 88,
    KEY_KPENTER = 96,
    KEY_RIGHTCTRL = 97,
    KEY_KPSLASH = 98,
    KEY_SYSRQ = 99,
    KEY_RIGHTALT = 100,
    KEY_HOME = 102,
    KEY_UP = 103,
    KEY_PAGEUP = 104,
    KEY_LEFT = 105,
    KEY_RIGHT = 106,
    KEY_END = 107,
    KEY_DOWN = 108,
    KEY_PAGEDOWN = 109,
    KEY_INSERT = 110,
    KEY_DELETE = 111,
    KEY_LEFTMETA = 125,
    KEY_RIGHTMETA = 126,
    KEY_COMPOSE = 127,
    BTN_LEFT = 0x110,
    BTN_RIGHT = 0x111,
    BTN_MIDDLE = 0x112,
}

/// Linux `struct input_event` (64 位布局, 24 字节).
///
/// 字段名避开 Rust 关键字: `ev_type` 对应 C 的 `type`. 序列化/反序列化由
/// 内核与用户态按字段逐项写入字节缓冲, 不依赖结构体 padding 或裸指针转换.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InputEvent {
    /// 秒级时间戳 (`tv_sec`).
    pub time_sec: i64,
    /// 微秒级时间戳 (`tv_usec`).
    pub time_usec: i64,
    /// 事件类型 (`type`).
    pub ev_type: u16,
    /// 事件码 (`code`).
    pub code: u16,
    /// 事件值 (`value`).
    pub value: i32,
}

impl InputEvent {
    /// 按小端/本机字节序写入 24 字节缓冲; 缓冲不足返回 `false`.
    #[must_use]
    pub fn encode(self, out: &mut [u8]) -> bool {
        if out.len() < INPUT_EVENT_SIZE {
            return false;
        }
        out[0..8].copy_from_slice(&self.time_sec.to_ne_bytes());
        out[8..16].copy_from_slice(&self.time_usec.to_ne_bytes());
        out[16..18].copy_from_slice(&self.ev_type.to_ne_bytes());
        out[18..20].copy_from_slice(&self.code.to_ne_bytes());
        out[20..24].copy_from_slice(&self.value.to_ne_bytes());
        true
    }

    /// 从至少 24 字节的缓冲解码事件; 缓冲不足返回 `None`.
    #[must_use]
    pub fn decode(raw: &[u8]) -> Option<Self> {
        if raw.len() < INPUT_EVENT_SIZE {
            return None;
        }
        let mut sec = [0u8; 8];
        let mut usec = [0u8; 8];
        let mut ev_type = [0u8; 2];
        let mut code = [0u8; 2];
        let mut value = [0u8; 4];
        sec.copy_from_slice(&raw[0..8]);
        usec.copy_from_slice(&raw[8..16]);
        ev_type.copy_from_slice(&raw[16..18]);
        code.copy_from_slice(&raw[18..20]);
        value.copy_from_slice(&raw[20..24]);
        Some(Self {
            time_sec: i64::from_ne_bytes(sec),
            time_usec: i64::from_ne_bytes(usec),
            ev_type: u16::from_ne_bytes(ev_type),
            code: u16::from_ne_bytes(code),
            value: i32::from_ne_bytes(value),
        })
    }
}

/// Linux `struct input_id` (8 字节).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InputId {
    /// 总线类型 (`BUS_*`).
    pub bustype: u16,
    /// 厂商 ID.
    pub vendor: u16,
    /// 产品 ID.
    pub product: u16,
    /// 版本号.
    pub version: u16,
}

/// 构造 evdev 读 ioctl 请求号 (`_IOC(_IOC_READ, 'E', nr, len)`).
const fn evdev_ioc_read(nr: u32, len: u32) -> u32 {
    (2u32 << 30) | ((len & 0x3FFF) << 16) | (0x45u32 << 8) | (nr & 0xFF)
}

/// `EVIOCGVERSION` — 读取 evdev 协议版本 (`i32`).
pub const EVIOCGVERSION: u32 = evdev_ioc_read(0x01, 4);

/// `EVIOCGID` — 读取 `struct input_id`.
pub const EVIOCGID: u32 = evdev_ioc_read(0x02, 8);

/// `EVIOCGNAME(len)` — 读取设备名称, 请求号由 [`eviocgname`] 构造.
pub const EVIOCGNAME_NR: u32 = 0x06;

/// `EVIOCGBIT(ev, len)` 的事件码基值.
pub const EVIOCGBIT_NR_BASE: u32 = 0x20;

/// 构造 `EVIOCGNAME(len)` 请求号.
#[must_use]
pub const fn eviocgname(len: u32) -> u32 {
    evdev_ioc_read(EVIOCGNAME_NR, len)
}

/// 构造 `EVIOCGBIT(ev, len)` 请求号.
#[must_use]
pub const fn eviocgbits(ev: u32, len: u32) -> u32 {
    evdev_ioc_read(EVIOCGBIT_NR_BASE + (ev & 0x1F), len)
}

/// 若 `cmd` 为合法读型 `EVIOCGNAME`, 返回其长度字段.
#[must_use]
pub const fn eviocgname_len(cmd: u32) -> Option<u32> {
    if (cmd >> 30) != 2 || ((cmd >> 8) & 0xFF) != 0x45 || (cmd & 0xFF) != EVIOCGNAME_NR {
        return None;
    }
    Some((cmd >> 16) & 0x3FFF)
}

/// 若 `cmd` 为合法读型 `EVIOCGBIT(ev, len)`, 返回 `(ev, len)`.
#[must_use]
pub const fn eviocgbit_request(cmd: u32) -> Option<(u32, u32)> {
    if (cmd >> 30) != 2 || ((cmd >> 8) & 0xFF) != 0x45 {
        return None;
    }
    let nr = cmd & 0xFF;
    if nr < EVIOCGBIT_NR_BASE || nr >= EVIOCGBIT_NR_BASE + 0x20 {
        return None;
    }
    Some((nr - EVIOCGBIT_NR_BASE, (cmd >> 16) & 0x3FFF))
}
