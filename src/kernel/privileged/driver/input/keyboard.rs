//! PS/2 键盘驱动 (x86_64).
//!
//! 职责边界:
//! - 硬件侧: 初始化 i8042 键盘、协商扫描码集 1、更新 LED、处理 IRQ1;
//! - 解释侧: 扫描码 → Linux keycode (含 `E0` 扩展键与释放码), 维护修饰键状态;
//! - 兼容侧: 普通字符按键继续进入 active VT ASCII 输入环, 既有 `/dev/console`
//!   逐字节行为不变; `Ctrl+Alt+F1..F12` 与 `Alt+Left/Right` 在入队前消费;
//! - evdev 侧: 每个按键/释放事件 (含扩展键、修饰键) 以 `EV_KEY` + `EV_SYN`
//!   投递到 `functions::driver::input` 的队列.
//!
//! 端口访问集中在 `ps2` 模块, 本模块不再自行创建 `IoPort`.

#![deny(missing_docs)]

use super::capabilities::KEYBOARD_KEYS;
use super::evdev;
use super::ps2;
use crate::privileged::console::vt::{
    active, clear_input, input_pending, pop_input_active, push_input_active,
};
use crate::privileged::driver::{DeviceInfo, DeviceType, Driver, DriverError, DriverResult};
use crate::privileged::sync::IrqSpinLock as Mutex;
use alloc::boxed::Box;
use edgine_abi::input::{
    BUS_I8042, KEY_0, KEY_1, KEY_2, KEY_3, KEY_4, KEY_5, KEY_6, KEY_7, KEY_8, KEY_9, KEY_A,
    KEY_APOSTROPHE, KEY_B, KEY_BACKSLASH, KEY_BACKSPACE, KEY_C, KEY_CAPSLOCK, KEY_COMMA,
    KEY_COMPOSE, KEY_D, KEY_DELETE, KEY_DOT, KEY_DOWN, KEY_E, KEY_END, KEY_ENTER, KEY_EQUAL,
    KEY_ESC, KEY_F, KEY_F1, KEY_F2, KEY_F3, KEY_F4, KEY_F5, KEY_F6, KEY_F7, KEY_F8, KEY_F9,
    KEY_F10, KEY_F11, KEY_F12, KEY_G, KEY_GRAVE, KEY_H, KEY_HOME, KEY_I, KEY_INSERT, KEY_J, KEY_K,
    KEY_KP0, KEY_KP1, KEY_KP2, KEY_KP3, KEY_KP4, KEY_KP5, KEY_KP6, KEY_KP7, KEY_KP8, KEY_KP9,
    KEY_KPASTERISK, KEY_KPDOT, KEY_KPENTER, KEY_KPMINUS, KEY_KPPLUS, KEY_KPSLASH, KEY_L, KEY_LEFT,
    KEY_LEFTALT, KEY_LEFTBRACE, KEY_LEFTCTRL, KEY_LEFTMETA, KEY_LEFTSHIFT, KEY_M, KEY_MINUS, KEY_N,
    KEY_NUMLOCK, KEY_O, KEY_P, KEY_PAGEDOWN, KEY_PAGEUP, KEY_Q, KEY_R, KEY_RIGHT, KEY_RIGHTALT,
    KEY_RIGHTBRACE, KEY_RIGHTCTRL, KEY_RIGHTMETA, KEY_RIGHTSHIFT, KEY_S, KEY_SCROLLLOCK,
    KEY_SEMICOLON, KEY_SLASH, KEY_SPACE, KEY_SYSRQ, KEY_T, KEY_TAB, KEY_U, KEY_UP, KEY_V, KEY_W,
    KEY_X, KEY_Y, KEY_Z,
};

// ============================================================================
// 常量与映射表
// ============================================================================

/// 标准 US QWERTY 键盘 Scancode Set 1 映射表 (ASCII, 无修饰键).
pub(crate) const SCANCODE_TABLE: &[u8; 87] = &[
    0x00, 0x1B, b'1', b'2', b'3', b'4', b'5', b'6', b'7', b'8', b'9', b'0', b'-', b'=', 0x08, 0x09,
    b'q', b'w', b'e', b'r', b't', b'y', b'u', b'i', b'o', b'p', b'[', b']', 0x0D, 0x00, b'a', b's',
    b'd', b'f', b'g', b'h', b'j', b'k', b'l', b';', b'\'', b'`', 0x00, b'\\', b'z', b'x', b'c',
    b'v', b'b', b'n', b'm', b',', b'.', b'/', 0x00, b'*', 0x00, b' ', 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x7F, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
];

/// Shift 修饰键下的字符映射表.
pub(crate) const SHIFT_TABLE: &[u8; 87] = &[
    0x00, 0x1B, b'!', b'@', b'#', b'$', b'%', b'^', b'&', b'*', b'(', b')', b'_', b'+', 0x08, 0x09,
    b'Q', b'W', b'E', b'R', b'T', b'Y', b'U', b'I', b'O', b'P', b'{', b'}', 0x0D, 0x00, b'A', b'S',
    b'D', b'F', b'G', b'H', b'J', b'K', b'L', b':', b'"', b'~', 0x00, b'|', b'Z', b'X', b'C', b'V',
    b'B', b'N', b'M', b'<', b'>', b'?', 0x00, b'*', 0x00, b' ', 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x7F, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
];

/// Set 1 基础扫描码 → Linux keycode 表 (下标 0x00..=0x58; 0 表示无映射).
const KEYCODE_TABLE: [u16; 0x59] = [
    0,
    KEY_ESC,
    KEY_1,
    KEY_2,
    KEY_3,
    KEY_4,
    KEY_5,
    KEY_6,
    KEY_7,
    KEY_8,
    KEY_9,
    KEY_0,
    KEY_MINUS,
    KEY_EQUAL,
    KEY_BACKSPACE,
    KEY_TAB,
    KEY_Q,
    KEY_W,
    KEY_E,
    KEY_R,
    KEY_T,
    KEY_Y,
    KEY_U,
    KEY_I,
    KEY_O,
    KEY_P,
    KEY_LEFTBRACE,
    KEY_RIGHTBRACE,
    KEY_ENTER,
    KEY_LEFTCTRL,
    KEY_A,
    KEY_S,
    KEY_D,
    KEY_F,
    KEY_G,
    KEY_H,
    KEY_J,
    KEY_K,
    KEY_L,
    KEY_SEMICOLON,
    KEY_APOSTROPHE,
    KEY_GRAVE,
    KEY_LEFTSHIFT,
    KEY_BACKSLASH,
    KEY_Z,
    KEY_X,
    KEY_C,
    KEY_V,
    KEY_B,
    KEY_N,
    KEY_M,
    KEY_COMMA,
    KEY_DOT,
    KEY_SLASH,
    KEY_RIGHTSHIFT,
    KEY_KPASTERISK,
    KEY_LEFTALT,
    KEY_SPACE,
    KEY_CAPSLOCK,
    KEY_F1,
    KEY_F2,
    KEY_F3,
    KEY_F4,
    KEY_F5,
    KEY_F6,
    KEY_F7,
    KEY_F8,
    KEY_F9,
    KEY_F10,
    KEY_NUMLOCK,
    KEY_SCROLLLOCK,
    KEY_KP7,
    KEY_KP8,
    KEY_KP9,
    KEY_KPMINUS,
    KEY_KP4,
    KEY_KP5,
    KEY_KP6,
    KEY_KPPLUS,
    KEY_KP1,
    KEY_KP2,
    KEY_KP3,
    KEY_KP0,
    KEY_KPDOT,
    0,
    0,
    0,
    KEY_F11,
    KEY_F12,
];

/// `E0` 扩展扫描码 → Linux keycode.
fn extended_keycode(code: u8) -> u16 {
    match code {
        0x1C => KEY_KPENTER,
        0x1D => KEY_RIGHTCTRL,
        0x35 => KEY_KPSLASH,
        0x37 => KEY_SYSRQ,
        0x38 => KEY_RIGHTALT,
        0x47 => KEY_HOME,
        0x48 => KEY_UP,
        0x49 => KEY_PAGEUP,
        0x4B => KEY_LEFT,
        0x4D => KEY_RIGHT,
        0x4F => KEY_END,
        0x50 => KEY_DOWN,
        0x51 => KEY_PAGEDOWN,
        0x52 => KEY_INSERT,
        0x53 => KEY_DELETE,
        0x5B => KEY_LEFTMETA,
        0x5C => KEY_RIGHTMETA,
        0x5D => KEY_COMPOSE,
        _ => 0,
    }
}

/// 扫描码 (去前缀后的码值) 与扩展标记 → Linux keycode; 无映射返回 0.
///
/// 该函数是纯映射, 不读写硬件, 供 `handle_interrupt` 与 host 单测共用.
#[must_use]
pub(crate) fn map_scancode(code: u8, extended: bool) -> u16 {
    if extended {
        return extended_keycode(code);
    }
    KEYCODE_TABLE.get(usize::from(code)).copied().unwrap_or(0)
}

/// 按键码到 `SpecialKey` (extended 与非 extended 共用语义).
fn keycode_special(keycode: u16) -> SpecialKey {
    match keycode {
        KEY_ESC => SpecialKey::Escape,
        KEY_ENTER => SpecialKey::Enter,
        KEY_TAB => SpecialKey::Tab,
        KEY_BACKSPACE => SpecialKey::Backspace,
        KEY_SPACE => SpecialKey::Space,
        KEY_INSERT => SpecialKey::Insert,
        KEY_DELETE => SpecialKey::Delete,
        KEY_HOME => SpecialKey::Home,
        KEY_END => SpecialKey::End,
        KEY_PAGEUP => SpecialKey::PageUp,
        KEY_PAGEDOWN => SpecialKey::PageDown,
        KEY_UP => SpecialKey::ArrowUp,
        KEY_DOWN => SpecialKey::ArrowDown,
        KEY_LEFT => SpecialKey::ArrowLeft,
        KEY_RIGHT => SpecialKey::ArrowRight,
        KEY_F1 => SpecialKey::F1,
        KEY_F2 => SpecialKey::F2,
        KEY_F3 => SpecialKey::F3,
        KEY_F4 => SpecialKey::F4,
        KEY_F5 => SpecialKey::F5,
        KEY_F6 => SpecialKey::F6,
        KEY_F7 => SpecialKey::F7,
        KEY_F8 => SpecialKey::F8,
        KEY_F9 => SpecialKey::F9,
        KEY_F10 => SpecialKey::F10,
        KEY_F11 => SpecialKey::F11,
        KEY_F12 => SpecialKey::F12,
        _ => SpecialKey::None,
    }
}

/// 按键码是否属于会占用 LED/修饰状态的键.
fn is_modifier_key(keycode: u16) -> bool {
    matches!(
        keycode,
        KEY_LEFTSHIFT
            | KEY_RIGHTSHIFT
            | KEY_LEFTCTRL
            | KEY_RIGHTCTRL
            | KEY_LEFTALT
            | KEY_RIGHTALT
            | KEY_CAPSLOCK
            | KEY_NUMLOCK
            | KEY_SCROLLLOCK
    )
}

// ============================================================================
// 特殊按键定义 (保留旧测试与 VT 映射接口)
// ============================================================================

/// 特殊按键枚举.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpecialKey {
    /// 无效按键
    None,
    /// Enter 回车
    Enter,
    /// Tab 制表符
    Tab,
    /// Backspace 退格
    Backspace,
    /// Space 空格
    Space,
    /// Escape 退出
    Escape,
    /// Delete 删除
    Delete,
    /// Insert 插入
    Insert,
    /// Home 首行
    Home,
    /// End 尾行
    End,
    /// `PageUp` 上翻页
    PageUp,
    /// `PageDown` 下翻页
    PageDown,
    /// 上箭头
    ArrowUp,
    /// 下箭头
    ArrowDown,
    /// 左箭头
    ArrowLeft,
    /// 右箭头
    ArrowRight,
    /// F1 功能键
    F1,
    /// F2 功能键
    F2,
    /// F3 功能键
    F3,
    /// F4 功能键
    F4,
    /// F5 功能键
    F5,
    /// F6 功能键
    F6,
    /// F7 功能键
    F7,
    /// F8 功能键
    F8,
    /// F9 功能键
    F9,
    /// F10 功能键
    F10,
    /// F11 功能键
    F11,
    /// F12 功能键
    F12,
}

/// 旧式特殊按键 scancode 映射 (仅保持单测/历史接口; 运行时走 keycode).
#[cfg(test)]
pub(crate) fn get_special_key(scancode: u8) -> SpecialKey {
    match scancode {
        0x0D => SpecialKey::Enter,
        0x0F => SpecialKey::Tab,
        0x0E => SpecialKey::Backspace,
        0x39 => SpecialKey::Space,
        0x01 => SpecialKey::Escape,
        0x53 => SpecialKey::Delete,
        0x52 => SpecialKey::Insert,
        0x47 => SpecialKey::Home,
        0x4F => SpecialKey::End,
        0x49 => SpecialKey::PageUp,
        0x51 => SpecialKey::PageDown,
        0x48 => SpecialKey::ArrowUp,
        0x50 => SpecialKey::ArrowDown,
        0x4B => SpecialKey::ArrowLeft,
        0x4D => SpecialKey::ArrowRight,
        0x3B => SpecialKey::F1,
        0x3C => SpecialKey::F2,
        0x3D => SpecialKey::F3,
        0x3E => SpecialKey::F4,
        0x3F => SpecialKey::F5,
        0x40 => SpecialKey::F6,
        0x41 => SpecialKey::F7,
        0x42 => SpecialKey::F8,
        0x43 => SpecialKey::F9,
        0x44 => SpecialKey::F10,
        0x57 => SpecialKey::F11,
        0x58 => SpecialKey::F12,
        _ => SpecialKey::None,
    }
}

/// 特殊按键到 VT 号的映射 — 仅 `Ctrl+Alt+F1..F12` 直达前 12 个 VT.
fn special_to_vt(key: SpecialKey) -> Option<u8> {
    match key {
        SpecialKey::F1 => Some(1),
        SpecialKey::F2 => Some(2),
        SpecialKey::F3 => Some(3),
        SpecialKey::F4 => Some(4),
        SpecialKey::F5 => Some(5),
        SpecialKey::F6 => Some(6),
        SpecialKey::F7 => Some(7),
        SpecialKey::F8 => Some(8),
        SpecialKey::F9 => Some(9),
        SpecialKey::F10 => Some(10),
        SpecialKey::F11 => Some(11),
        SpecialKey::F12 => Some(12),
        _ => None,
    }
}

// ============================================================================
// 修饰键状态
// ============================================================================

/// 左右成对修饰键 (Shift / Ctrl / Alt) 的按下状态.
#[derive(Debug, Clone, Copy, Default)]
pub struct ModifierPair {
    /// 左侧键是否按下
    pub left: bool,
    /// 右侧键是否按下
    pub right: bool,
}

/// 锁定键 (Caps Lock / Num Lock / Scroll Lock) 的激活状态.
#[derive(Debug, Clone, Copy, Default)]
pub struct LockKeys {
    /// Caps Lock 是否激活
    pub caps: bool,
    /// Num Lock 是否激活
    pub num: bool,
    /// Scroll Lock 是否激活
    pub scroll: bool,
}

/// 键盘修饰键状态.
#[derive(Debug, Clone, Copy)]
pub struct ModifierState {
    /// Shift 键状态
    pub shift: ModifierPair,
    /// Ctrl 键状态
    pub ctrl: ModifierPair,
    /// Alt 键状态
    pub alt: ModifierPair,
    /// 锁定键状态
    pub locks: LockKeys,
}

impl Default for ModifierState {
    fn default() -> Self {
        Self {
            shift: ModifierPair::default(),
            ctrl: ModifierPair::default(),
            alt: ModifierPair::default(),
            locks: LockKeys {
                caps: false,
                num: true,
                scroll: false,
            },
        }
    }
}

impl ModifierState {
    /// 检查是否有 Shift 键按下
    #[inline]
    #[must_use]
    pub fn shift_pressed(self) -> bool {
        self.shift.left || self.shift.right
    }

    /// 检查是否有 Ctrl 键按下
    #[inline]
    #[must_use]
    pub fn ctrl_pressed(self) -> bool {
        self.ctrl.left || self.ctrl.right
    }

    /// 检查是否有 Alt 键按下
    #[inline]
    #[must_use]
    pub fn alt_pressed(self) -> bool {
        self.alt.left || self.alt.right
    }

    /// 计算 LED 状态字节
    #[must_use]
    pub fn to_led_byte(self) -> u8 {
        let mut led: u8 = 0;
        if self.locks.scroll {
            led |= KB_LED_SCROLL_LOCK;
        }
        if self.locks.num {
            led |= KB_LED_NUM_LOCK;
        }
        if self.locks.caps {
            led |= KB_LED_CAPS_LOCK;
        }
        led
    }

    /// 按 keycode 与按下状态更新修饰状态; 返回是否需要刷新 LED.
    fn update(&mut self, keycode: u16, pressed: bool) -> bool {
        match keycode {
            KEY_LEFTSHIFT => self.shift.left = pressed,
            KEY_RIGHTSHIFT => self.shift.right = pressed,
            KEY_LEFTCTRL => self.ctrl.left = pressed,
            KEY_RIGHTCTRL => self.ctrl.right = pressed,
            KEY_LEFTALT => self.alt.left = pressed,
            KEY_RIGHTALT => self.alt.right = pressed,
            KEY_CAPSLOCK if pressed => {
                self.locks.caps = !self.locks.caps;
                return true;
            }
            KEY_NUMLOCK if pressed => {
                self.locks.num = !self.locks.num;
                return true;
            }
            KEY_SCROLLLOCK if pressed => {
                self.locks.scroll = !self.locks.scroll;
                return true;
            }
            _ => {}
        }
        false
    }
}

/// LED 标志位 (私有常量, 与 `to_led_byte` 对应).
const KB_LED_SCROLL_LOCK: u8 = 0x01;
const KB_LED_NUM_LOCK: u8 = 0x02;
const KB_LED_CAPS_LOCK: u8 = 0x04;

// ============================================================================
// 键盘命令序列 (经共享 ps2 端口)
// ============================================================================

/// 键盘命令: 重置.
const KB_CMD_RESET: u8 = 0xFF;
/// 键盘命令: 设置 LED.
const KB_CMD_SET_LED: u8 = 0xED;
/// 键盘命令: 查询/设置扫描码集.
const KB_CMD_SCANCODE: u8 = 0xF0;

/// 更新键盘 LED 状态.
fn update_leds(modifiers: ModifierState) {
    let _ = ps2::send_data(KB_CMD_SET_LED);
    let _ = ps2::read_data();
    let _ = ps2::send_data(modifiers.to_led_byte());
    let _ = ps2::read_data();
}

/// 查询当前扫描码集.
fn query_scancode_set() -> Option<u8> {
    let _ = ps2::send_data(KB_CMD_SCANCODE);
    let _ = ps2::send_data(0x00);
    let _ = ps2::read_data();
    ps2::read_data()
}

/// 切换到指定扫描码集.
fn switch_scancode_set(set: u8) -> bool {
    let _ = ps2::send_data(KB_CMD_SCANCODE);
    let _ = ps2::send_data(set);
    matches!(ps2::read_data(), Some(0xFA))
}

/// 协商扫描码集: 查询当前 set, 若非 set 1 则切换.
fn negotiate_scancode_set() {
    if let Some(current) = query_scancode_set() {
        match current {
            1 => {}
            2 | 3 => {
                if !switch_scancode_set(1) {
                    crate::klog_warn!(
                        Driver,
                        "keyboard: 扫描码集 {}→1 切换失败, 使用 Set 1 映射",
                        current
                    );
                }
            }
            _ => {
                crate::klog_warn!(Driver, "keyboard: 未知扫描码集 {}, 假设 Set 1", current);
            }
        }
    }
}

/// PS/2 控制器自检.
fn ps2_self_test() -> DriverResult<()> {
    let _ = ps2::send_command(0xAA);
    match ps2::read_data() {
        Some(0x55) => Ok(()),
        _ => Err(DriverError::HardwareError),
    }
}

/// 键盘重置: 发送 0xFF 期望收到 ACK.
fn keyboard_reset() -> DriverResult<()> {
    let _ = ps2::send_data(KB_CMD_RESET);
    match ps2::read_data() {
        Some(0xFA) => Ok(()),
        _ => Err(DriverError::HardwareError),
    }
}

// ============================================================================
// 驱动器
// ============================================================================

/// PS/2 键盘驱动器.
pub struct KeyboardDriver {
    /// 修饰键状态
    modifiers: ModifierState,
    /// 设备信息
    info: DeviceInfo,
    /// 是否已初始化
    initialized: bool,
    /// 是否处于 `E0` 扩展前缀之后
    extended: bool,
    /// evdev 设备号; `None` 表示核心未注册设备 (仅 legacy 路径).
    evdev_id: Option<u8>,
    /// 当前已按下的键位集合 (bit = keycode, 0..127), 用于重复/释放判定.
    pressed_bits: u128,
    /// 因 VT 热键被消费的键位集合, 保证释放也不会漏进 evdev.
    suppressed_bits: u128,
}

impl Driver for KeyboardDriver {
    fn name(&self) -> &'static str {
        "PS/2 Keyboard"
    }

    fn device_type(&self) -> DeviceType {
        DeviceType::Input
    }

    fn init(&mut self) -> DriverResult<()> {
        ps2::drain_output();
        if ps2_self_test().is_err() {
            let _ = keyboard_reset();
            if ps2_self_test().is_err() {
                return Err(DriverError::HardwareError);
            }
        }
        negotiate_scancode_set();
        update_leds(self.modifiers);
        clear_input(active());
        self.initialized = true;
        Ok(())
    }

    fn shutdown(&mut self) -> DriverResult<()> {
        self.initialized = false;
        Ok(())
    }

    fn is_ready(&self) -> bool {
        self.initialized
    }

    fn status(&self) -> &'static str {
        if self.initialized {
            "Ready"
        } else {
            "Not initialized"
        }
    }
}

impl Default for KeyboardDriver {
    fn default() -> Self {
        Self::new()
    }
}

impl KeyboardDriver {
    /// 创建新的键盘驱动实例 (纯状态对象, 不触碰端口).
    #[must_use]
    pub fn new() -> Self {
        Self {
            modifiers: ModifierState::default(),
            info: DeviceInfo::new("ps2_keyboard", DeviceType::Input),
            initialized: false,
            extended: false,
            evdev_id: None,
            pressed_bits: 0,
            suppressed_bits: 0,
        }
    }

    /// 绑定 evdev 设备号 (由 `keyboard_init` 注册设备后调用).
    fn bind_evdev(&mut self, id: Option<u8>) {
        self.evdev_id = id;
    }

    /// 发布按键事件到 evdev (若已注册).
    fn emit_evdev(&self, keycode: u16, value: i32) {
        if let Some(id) = self.evdev_id {
            evdev::emit(id, edgine_abi::input::EV_KEY, keycode, value);
            evdev::emit_sync(id);
        }
    }

    /// 检查是否 VT 热键并执行切换; 返回是否消费该按键.
    fn handle_vt_hotkey(&mut self, keycode: u16, pressed: bool) -> bool {
        let bit = keycode_bit(keycode);
        let Some(mask) = bit else {
            return false;
        };
        if !pressed && (self.suppressed_bits & mask) != 0 {
            self.suppressed_bits &= !mask;
            return true;
        }
        if !pressed {
            return false;
        }
        let special = keycode_special(keycode);
        let is_alt_only = self.modifiers.alt_pressed() && !self.modifiers.ctrl_pressed();
        let is_ctrl_alt = self.modifiers.ctrl_pressed() && self.modifiers.alt_pressed();
        if is_ctrl_alt && let Some(vt) = special_to_vt(special) {
            super::request_vt_switch(vt);
            self.suppressed_bits |= mask;
            return true;
        }
        if is_alt_only {
            match special {
                SpecialKey::ArrowLeft => {
                    super::request_vt_cycle(-1);
                    self.suppressed_bits |= mask;
                    return true;
                }
                SpecialKey::ArrowRight => {
                    super::request_vt_cycle(1);
                    self.suppressed_bits |= mask;
                    return true;
                }
                _ => {}
            }
        }
        false
    }

    /// 处理 IRQ1 键盘中断.
    ///
    /// 返回 `Some(ascii)` 仅用于既有控制台输入环；evdev 事件独立投递,
    /// 不依赖返回值.
    pub fn handle_interrupt(&mut self) -> Option<u8> {
        let scancode = ps2::read_data()?;
        if scancode == 0xE0 {
            self.extended = true;
            return None;
        }
        if scancode == 0xE1 {
            // Pause 序列 (E1 前缀) 不在首轮支持范围, 清除前缀状态.
            self.extended = false;
            return None;
        }
        let pressed = (scancode & 0x80) == 0;
        let base = scancode & 0x7F;
        let extended = self.extended;
        self.extended = false;
        let keycode = map_scancode(base, extended);
        if keycode == 0 {
            return None;
        }

        // 修饰/锁定状态先更新, 这样 Ctrl+Alt+F* 与后续字符都看到最新状态.
        if self.modifiers.update(keycode, pressed) {
            update_leds(self.modifiers);
        }

        let bit = keycode_bit(keycode);
        // VT 热键: 按下时消费并登记, 释放时也消费, 不进入 evdev 队列.
        if self.handle_vt_hotkey(keycode, pressed) {
            if let Some(mask) = bit {
                if pressed {
                    self.pressed_bits |= mask;
                } else {
                    self.pressed_bits &= !mask;
                }
            }
            return None;
        }

        // evdev 事件: 按下 (含重复值 2) / 释放 (0) 全量投递.
        let value = if pressed {
            match bit {
                Some(mask) if (self.pressed_bits & mask) != 0 => 2,
                _ => 1,
            }
        } else {
            0
        };
        if let Some(mask) = bit {
            if pressed {
                self.pressed_bits |= mask;
            } else {
                self.pressed_bits &= !mask;
            }
        }
        self.emit_evdev(keycode, value);

        // 修饰键/锁定键不进 ASCII 输入环.
        if is_modifier_key(keycode) {
            return None;
        }
        // 特殊键 (方向键/F 键/PageUp 等) 不再进 legacy ASCII 环.
        if keycode_special(keycode) != SpecialKey::None {
            return None;
        }
        if !pressed {
            return None;
        }

        // 基础扫描码范围内才查 ASCII 表 (扩展键/小键盘无字符).
        let base_index = usize::from(base);
        if extended || base_index >= SCANCODE_TABLE.len() {
            return None;
        }
        let ascii = if self.modifiers.shift_pressed() ^ self.modifiers.locks.caps {
            SHIFT_TABLE[base_index]
        } else {
            SCANCODE_TABLE[base_index]
        };
        if ascii != 0x00 {
            let _ = push_input_active(ascii);
            Some(ascii)
        } else {
            None
        }
    }

    /// 读取一个字符 (非阻塞) — 队列在 VT 层, 按 active VT 取.
    #[must_use]
    pub fn read_char() -> Option<u8> {
        pop_input_active()
    }

    /// 获取当前修饰键状态.
    #[must_use]
    pub fn get_modifiers(&self) -> &ModifierState {
        &self.modifiers
    }

    /// 获取设备信息.
    #[must_use]
    pub fn get_info(&self) -> &DeviceInfo {
        &self.info
    }
}

/// keycode → 128 位掩码; 超出范围返回 `None`.
fn keycode_bit(keycode: u16) -> Option<u128> {
    if keycode < 128 {
        Some(1u128 << keycode)
    } else {
        None
    }
}

// ============================================================================
// FFI 兼容接口
// ============================================================================

/// 全局键盘驱动实例 (无 unsafe, Mutex 保护).
static KEYBOARD_DEVICE: Mutex<Option<Box<KeyboardDriver>>> = Mutex::new(None);

/// 注册 IRQ1 并接通 IOAPIC 路由.
#[cfg(target_arch = "x86_64")]
fn register_keyboard_irq() {
    use crate::privileged::idt::{IRQ_BASE, IdtManager};

    extern "C" fn entry(_frame: *mut crate::privileged::idt::InterruptFrame) {
        keyboard_irq_handler();
    }

    if IdtManager::instance()
        .register_irq(1, entry, "ps2-keyboard", 0)
        .is_err()
    {
        crate::klog_warn!(Driver, "keyboard: IRQ1 IDT 注册失败, 键盘只能轮询/不可用");
        return;
    }
    let apic_id = crate::privileged::glue::low_u8_from_u32(crate::privileged::arch::apic::get_id());
    if crate::privileged::arch::ioapic::route_intx_irq(1, IRQ_BASE + 1, apic_id).is_err() {
        crate::klog_warn!(Driver, "keyboard: IRQ1 IOAPIC 路由失败, 键盘不可用");
        return;
    }
    IdtManager::enable_irq(1);
}

/// 初始化键盘 (C 兼容接口).
// SAFETY: FFI 导出函数，通过 C ABI 与外部代码互操作
#[unsafe(no_mangle)]
pub extern "C" fn keyboard_init() {
    if ps2::init_ports().is_err() {
        crate::klog_warn!(Driver, "keyboard: PS/2 端口初始化失败");
        return;
    }
    let mut driver = Box::new(KeyboardDriver::new());
    if let Err(e) = driver.init() {
        crate::klog_warn!(Driver, "keyboard: driver init failed: {}", e);
        return;
    }
    // evdev 设备放在 IRQ 接线之前注册: 保证中断打开时 /dev/input/event0
    // 已存在且每个按键都有队列可投.
    let evdev_id = evdev::register_device(
        "edgine-ps2-keyboard",
        BUS_I8042,
        0x0001,
        0x0001,
        0x0100,
        KEYBOARD_KEYS,
        &[],
    );
    driver.bind_evdev(evdev_id);

    let raw_ptr: *mut KeyboardDriver = &raw mut *driver;
    let _id = crate::privileged::egdf::egdf_register_with_ops(
        "ps2_keyboard",
        crate::privileged::egdf::EGDFProto::Input,
        None,
        Some(1),
        raw_ptr.cast::<u8>(),
        crate::privileged::egdf::EGDFOps::Input(&PS2_KEYBOARD_INPUT_OPS),
    );

    *KEYBOARD_DEVICE.lock() = Some(driver);
}

/// 打开 IRQ1 路由 (必须在键盘与鼠标的 i8042 初始化全部完成之后调用).
///
/// 若在键盘初始化后立即开 IRQ1, 后续鼠标初始化通过控制器命令读取的应答字节
/// (状态无 AUX 标记) 会被 IRQ1 处理程序抢先读走, 导致鼠标握手失败.
pub(crate) fn keyboard_enable_irq() {
    register_keyboard_irq();
}

/// 处理键盘中断 (C 兼容接口).
// SAFETY: FFI 导出函数，通过 C ABI 与外部代码互操作
#[unsafe(no_mangle)]
pub extern "C" fn keyboard_irq_handler() {
    // 只消费真正来自键盘的数据; AUX 字节留给鼠标 IRQ12 路径.
    match ps2::read_status() {
        Some(status)
            if status & ps2::PS2_STATUS_OUTPUT_FULL != 0
                && status & ps2::PS2_STATUS_AUX_DATA == 0 => {}
        _ => return,
    }
    if let Some(mut guard) = KEYBOARD_DEVICE.try_lock()
        && let Some(ref mut driver) = *guard
    {
        driver.handle_interrupt();
    }
}

/// 读取字符 (C 兼容接口) — 委托到 EGDF 统一输入路径.
// SAFETY: FFI 导出函数，通过 C ABI 与外部代码互操作
#[unsafe(no_mangle)]
pub extern "C" fn keyboard_read_char() -> i32 {
    crate::privileged::egdf::egdf_input_read().map_or(-1, i32::from)
}

/// 检查是否有可读字符 (C 兼容接口) — 委托到 EGDF 统一输入路径.
// SAFETY: FFI 导出函数，通过 C ABI 与外部代码互操作
#[unsafe(no_mangle)]
pub extern "C" fn keyboard_has_char() -> i32 {
    i32::from(crate::privileged::egdf::egdf_input_has_data())
}

/// C 兼容别名: `keyboard_has_data`.
// SAFETY: FFI 导出函数，通过 C ABI 与外部代码互操作
#[unsafe(no_mangle)]
pub extern "C" fn keyboard_has_data() -> bool {
    keyboard_has_char() != 0
}

/// C 兼容别名: `keyboard_get_char`.
// SAFETY: FFI 导出函数，通过 C ABI 与外部代码互操作
#[unsafe(no_mangle)]
pub extern "C" fn keyboard_get_char() -> i32 {
    keyboard_read_char()
}

// EGDF InputOps 桥接定义文末: `PS2_KEYBOARD_INPUT_OPS` 需在文件底部
// 与静态读槽位一起声明, 使驱动注册表在 `keyboard_init` 中可见.

// ============================================================================
// 单元测试
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_scancode_table_basic() {
        assert_eq!(SCANCODE_TABLE[0x02], b'1');
        assert_eq!(SCANCODE_TABLE[0x03], b'2');
        assert_eq!(SCANCODE_TABLE[0x1E], b'a');
        assert_eq!(SCANCODE_TABLE[0x30], b'b');
        assert_eq!(SCANCODE_TABLE[0x39], b' ');
    }

    #[test]
    fn test_shift_table_basic() {
        assert_eq!(SHIFT_TABLE[0x02], b'!');
        assert_eq!(SHIFT_TABLE[0x03], b'@');
        assert_eq!(SHIFT_TABLE[0x1E], b'A');
        assert_eq!(SHIFT_TABLE[0x30], b'B');
    }

    #[test]
    fn test_special_keys() {
        assert_eq!(get_special_key(0x0D), SpecialKey::Enter);
        assert_eq!(get_special_key(0x0E), SpecialKey::Backspace);
        assert_eq!(get_special_key(0x48), SpecialKey::ArrowUp);
        assert_eq!(get_special_key(0x4B), SpecialKey::ArrowLeft);
        assert_eq!(get_special_key(0x57), SpecialKey::F11);
        assert_eq!(get_special_key(0x58), SpecialKey::F12);
        assert_eq!(get_special_key(0x00), SpecialKey::None);
    }

    #[test]
    fn test_scancode_to_keycode_e0_extended() {
        assert_eq!(map_scancode(0x1E, false), KEY_A);
        assert_eq!(map_scancode(0x1C, false), KEY_ENTER);
        assert_eq!(map_scancode(0x3B, false), KEY_F1);
        assert_eq!(map_scancode(0x48, true), KEY_UP);
        assert_eq!(map_scancode(0x4B, true), KEY_LEFT);
        assert_eq!(map_scancode(0x1D, true), KEY_RIGHTCTRL);
        assert_eq!(map_scancode(0x53, true), KEY_DELETE);
        assert_eq!(map_scancode(0x5B, true), KEY_LEFTMETA);
        assert_eq!(map_scancode(0x70, true), 0);
    }

    #[test]
    fn test_modifier_state_updates_and_caps() {
        let mut m = ModifierState::default();
        assert!(!m.update(KEY_LEFTSHIFT, true));
        assert!(m.shift_pressed());
        assert!(!m.update(KEY_LEFTSHIFT, false));
        assert!(!m.shift_pressed());
        assert!(m.update(KEY_CAPSLOCK, true));
        assert!(m.locks.caps);
        assert!(!m.update(KEY_CAPSLOCK, false));
        assert!(m.locks.caps);
    }

    #[test]
    fn test_modifier_state_default() {
        let mods = ModifierState::default();
        assert!(!mods.shift_pressed());
        assert!(!mods.ctrl_pressed());
        assert!(!mods.alt_pressed());
        assert!(!mods.locks.caps);
        assert!(mods.locks.num);
    }

    #[test]
    fn test_modifier_state_operations() {
        let mut mods = ModifierState::default();
        mods.shift.left = true;
        assert!(mods.shift_pressed());
        mods.shift.right = true;
        assert!(mods.shift_pressed());
        mods.shift.left = false;
        assert!(mods.shift_pressed());
        mods.locks.caps = true;
        assert!(mods.locks.caps);
        let led = mods.to_led_byte();
        assert!(led & KB_LED_CAPS_LOCK != 0);
        assert!(led & KB_LED_NUM_LOCK != 0);
    }

    #[test]
    fn test_driver_trait_meta() {
        let driver = KeyboardDriver::new();
        assert_eq!(driver.name(), "PS/2 Keyboard");
        assert_eq!(driver.device_type(), DeviceType::Input);
        assert!(!driver.is_ready());
        assert!(!driver.status().is_empty());
    }

    #[test]
    fn test_error_codes() {
        let err = DriverError::Busy;
        assert_eq!(err.to_string(), "Device busy");
    }

    #[test]
    fn test_release_and_repeat_evdev_values_through_mapping() {
        // 纯状态验证: 按下/抬起 keycode 相同, 重复按下应在 pressed_bits 中可检测.
        let keycode = map_scancode(0x1E, false);
        let mask = keycode_bit(keycode).expect("mask");
        let mut pressed = 0u128;
        let first = if (pressed & mask) != 0 { 2 } else { 1 };
        pressed |= mask;
        let second = if (pressed & mask) != 0 { 2 } else { 1 };
        assert_eq!((first, second), (1, 2));
        // 释放码的 bit7 在 handle_interrupt 中剥离后再送 map_scancode.
        assert_eq!(map_scancode(0x9E & 0x7F, false), KEY_A);
    }
}

// ============================================================================
// InputOps 桥接 — 供 EGDF 统一输入设备 I/O
// ============================================================================

use crate::privileged::egdf::InputOps;
use core::sync::atomic::{AtomicU8, Ordering};

extern "C" fn kb_input_read(driver_data: *mut u8) -> *const u8 {
    if driver_data.is_null() {
        return core::ptr::null();
    }
    // 队列在 VT 层 (按 active VT 索引), 驱动句柄只用于确认实例存在.
    KeyboardDriver::read_char().map_or(core::ptr::null(), |b| {
        // 使用原子槽位存放返回值, 调用方在返回后立即拷贝
        KB_READ_SLOT.store(b, Ordering::Relaxed);
        (&raw const KB_READ_SLOT).cast::<u8>()
    })
}

/// 临时存放 `read_char` 返回值的槽位 (原子操作保证线程安全)
static KB_READ_SLOT: AtomicU8 = AtomicU8::new(0);

extern "C" fn kb_input_has(driver_data: *mut u8) -> bool {
    if driver_data.is_null() {
        return false;
    }
    !input_pending(active())
}

extern "C" fn kb_input_irq(driver_data: *mut u8) {
    if driver_data.is_null() {
        return;
    }
    // SAFETY: driver_data 由 EGDF InputOps 契约保证有效。
    let kb = unsafe { &mut *(driver_data as usize as *mut KeyboardDriver) };
    kb.handle_interrupt();
}

/// PS/2 键盘的 EGDF `InputOps` 契约实现 (`read_char` / `has_char` / `handle_irq`)
pub static PS2_KEYBOARD_INPUT_OPS: InputOps = InputOps {
    read_char: kb_input_read,
    has_char: kb_input_has,
    handle_irq: kb_input_irq,
};
