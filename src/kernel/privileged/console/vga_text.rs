//! VGA 文本模式兜底控制台 (`0xB8000`) — 无帧缓冲时的唯一可见输出面.
//!
//! ## 为什么需要它
//!
//! 内核的显示面只有两条: 串口与帧缓冲上的 `GfxConsole`. 真机上若引导器没交
//! 可用线性帧缓冲 (BIOS `gfxpayload=text` / 无 VBE LFB / `BootFb` 拒绝布局),
//! `display_init` 只往串口打一行 warn 就继续无显示地跑 —— 没有串口时, "内核崩了"
//! 与 "显示关了" 在屏幕上是同一个现象 (全黑), 无法二分.
//!
//! 本模块补上 Linux `vgacon` 的角色: 直接写 `0xB8000` 的 80x25 文本显存, 与帧
//! 缓冲、GPU、显示控制器全部无关. 只要机器处于 VGA 文本模式, 内核就能出字.
//!
//! ## 与 `GfxConsole` 的关系
//!
//! - 初始化点最早 (`kernel_init` 第一条语句), 因此 `Edgine starting` 之前的历史
//!   都能落到屏上; 帧缓冲控制台一旦建立 (`gfx_console_init`), 本控制台立即
//!   `supersede` 让位, 不再重复绘制.
//! - 两者互斥而非叠加: 图形模式下写文本显存不可见, 文本模式下帧缓冲不存在.
//!
//! ## 并发约束
//!
//! 光标与绘制状态全在 `SCREEN: IrqSpinLock<Screen>` 内, 一整块字节的写入/滚动
//! 在锁内完成, 多核并发安全; 锁被占用时 `write_bytes` 直接丢弃该块 (`try_lock`),
//! 不在中断上下文自旋. 因此启动 AP 后本控制台继续输出 ——
//! `console::disable_gfx_console_for_smp` 只切 `GfxConsole`, 不波及这里.
//!
//! ## 已知边界 (SIMPLIFIED)
//!
//! - **不做硬件光标**: 不碰 `0x3D4/0x3D5` CRT 端口. 影响: 屏幕上看不到闪烁光标;
//!   需要光标时改用 `VgaConsole::set_cursor` (functions 层驱动) 或扩展本模块.
//! - **不做字符集映射**: VGA 文本 ROM 字体是 CP437, 非 ASCII 字符 (含全部中文日志)
//!   逐 UTF-8 序列折叠成单个 `?`. 影响: 中文日志在屏上不可读, ASCII 部分 (模块名、
//!   十六进制地址、`Entering Ring 3` 一类里程碑) 完整可读, 足以定位崩溃点.
//! - **依赖固件 MTRR**: 只经直射区别名 (`phys_to_virt`) 写, 不另建 UC 映射. 主流
//!   固件把 `0xA0000..0xC0000` 的固定范围 MTRR 声明为 UC, WB 会压不过它; 若某板
//!   把该段配成 WB 导致屏上不刷新, 需改为带 PCD 的专用映射.

use crate::privileged::mm::phys_to_virt;
use crate::privileged::sync::IrqSpinLock;
use core::sync::atomic::{AtomicBool, Ordering};

/// VGA 文本显存物理基址 (`0xB8000`, 80x25 字符 + 属性)
const VGA_TEXT_PHYS: u64 = 0xB_8000;
/// 文本列数
const COLS: usize = 80;
/// 文本行数
const ROWS: usize = 25;
/// 单元格总数
const CELLS: usize = COLS * ROWS;
/// 默认属性: 浅灰字 / 黑底
const ATTR_NORMAL: u8 = 0x07;
/// 崩溃横幅属性: 白字 / 红底
const ATTR_PANIC: u8 = 0x4F;

/// 是否已接管屏幕
static ACTIVE: AtomicBool = AtomicBool::new(false);
/// 是否已被帧缓冲控制台取代
static SUPERSEDED: AtomicBool = AtomicBool::new(false);

/// 文本显存在内核直射区的别名
#[inline]
fn base_ptr() -> *mut u16 {
    phys_to_virt(VGA_TEXT_PHYS) as *mut u16
}

/// 文本控制台光标与绘制状态 (不含裸指针, 守卫内独占)
struct Screen {
    /// 列
    x: usize,
    /// 行
    y: usize,
    /// 当前属性字节 (高 4 位背景 / 低 4 位前景)
    attr: u8,
    /// 待跳过的 UTF-8 续字节数
    utf8_skip: u8,
}

impl Screen {
    /// 初始状态 (全零, 可在 const 上下文构造)
    const fn new() -> Self {
        Self {
            x: 0,
            y: 0,
            attr: ATTR_NORMAL,
            utf8_skip: 0,
        }
    }

    /// 写一个单元格 (带边界断言; 只碰显存, 不读光标状态, 故为关联函数)
    fn put_cell(base: *mut u16, idx: usize, ch: u8, attr: u8) {
        debug_assert!(idx < CELLS, "VGA 文本单元格索引越界");
        let cell = (u16::from(attr) << 8) | u16::from(ch);
        // SAFETY: `base` 指向 80x25 文本显存 (0xB8000 的直射区别名, 4000 字节),
        //         `idx < CELLS` 已在 debug 断言与全部调用点保证, 写入落在显存内.
        unsafe { core::ptr::write_volatile(base.add(idx), cell) };
    }

    /// 读一个单元格 (只碰显存, 故为关联函数)
    fn get_cell(base: *mut u16, idx: usize) -> u16 {
        debug_assert!(idx < CELLS, "VGA 文本单元格索引越界");
        // SAFETY: 同 `put_cell`, 读取落在 4000 字节文本显存内.
        unsafe { core::ptr::read_volatile(base.add(idx)) }
    }

    /// 整屏填空白
    fn clear(&mut self, base: *mut u16) {
        for i in 0..CELLS {
            Self::put_cell(base, i, b' ', self.attr);
        }
        self.x = 0;
        self.y = 0;
    }

    /// 整体上滚一行, 末行填空
    fn scroll(&mut self, base: *mut u16) {
        for i in 0..(CELLS - COLS) {
            let v = Self::get_cell(base, i + COLS);
            Self::put_cell(base, i, (v & 0xFF) as u8, (v >> 8) as u8);
        }
        let last = CELLS - COLS;
        for i in 0..COLS {
            Self::put_cell(base, last + i, b' ', self.attr);
        }
    }

    /// 换行 (必要时滚动)
    fn newline(&mut self, base: *mut u16) {
        self.x = 0;
        if self.y + 1 >= ROWS {
            self.scroll(base);
            self.y = ROWS - 1;
        } else {
            self.y += 1;
        }
    }

    /// 写一个可见字符并推进光标
    fn put_char(&mut self, base: *mut u16, ch: u8) {
        Self::put_cell(base, self.y * COLS + self.x, ch, self.attr);
        self.x += 1;
        if self.x >= COLS {
            self.newline(base);
        }
    }

    /// 消费一个字节 (VT 语义子集: `\n` `\r` `\t` `\b` + 可打印 ASCII + 非 ASCII 折叠)
    fn put_byte(&mut self, base: *mut u16, b: u8) {
        match b {
            b'\n' => {
                self.utf8_skip = 0;
                self.newline(base);
            }
            b'\r' => {
                self.utf8_skip = 0;
                self.x = 0;
            }
            b'\t' => {
                self.utf8_skip = 0;
                let next = (self.x / 8 + 1) * 8;
                if next >= COLS {
                    self.newline(base);
                } else {
                    while self.x < next {
                        self.put_char(base, b' ');
                    }
                }
            }
            0x08 => {
                self.utf8_skip = 0;
                if self.x > 0 {
                    self.x -= 1;
                    Self::put_cell(base, self.y * COLS + self.x, b' ', self.attr);
                }
            }
            0x20..=0x7E => {
                self.utf8_skip = 0;
                self.put_char(base, b);
            }
            0x80..=0xBF => {
                // 续字节: 属于某个已折叠的序列时丢弃, 否则单独折叠
                if self.utf8_skip > 0 {
                    self.utf8_skip -= 1;
                } else {
                    self.put_char(base, b'?');
                }
            }
            _ => {
                // UTF-8 引导字节 (0xC0..=0xFF): 折叠成一个占位符, 并跳过后续续字节
                self.utf8_skip = match b {
                    0xC0..=0xDF => 1,
                    0xE0..=0xEF => 2,
                    _ => 3,
                };
                self.put_char(base, b'?');
            }
        }
    }
}

/// 光标与绘制状态 (BSP 单线程 boot 契约, 见模块文档)
static SCREEN: IrqSpinLock<Screen> = IrqSpinLock::new(Screen::new());

/// 初始化并接管屏幕 — 清屏后处于可用状态.
///
/// 幂等: 重复调用只会再次清屏, 不会破坏状态机.
///
/// 由 crate 根的 `kernel_init` 作为第一条语句调用 (跨 crate, 故为 `pub`).
pub fn init() {
    let base = base_ptr();
    let mut s = SCREEN.lock();
    s.attr = ATTR_NORMAL;
    s.utf8_skip = 0;
    s.clear(base);
    drop(s);
    ACTIVE.store(true, Ordering::Release);
}

/// 是否正在使用文本控制台
pub(crate) fn is_active() -> bool {
    ACTIVE.load(Ordering::Acquire) && !SUPERSEDED.load(Ordering::Acquire)
}

/// 让位给帧缓冲控制台 — 此后不再写文本显存
pub(crate) fn supersede() {
    SUPERSEDED.store(true, Ordering::Release);
}

/// 输出一段字节流 (非阻塞: 锁被占用时直接丢弃)
///
/// klog 的镜像路径在 `LOG_EMIT_LOCK` 之外调用本函数, 正常不会与 panic 路径
/// 争用同一把锁; 但 panic 可能发生在持锁瞬间, 故这里用 `try_lock` 保证不回环.
pub(crate) fn write_bytes(bytes: &[u8]) {
    if !is_active() {
        return;
    }
    let Some(mut s) = SCREEN.try_lock() else {
        return;
    };
    let base = base_ptr();
    for &b in bytes {
        s.put_byte(base, b);
    }
}

/// 文本控制台版崩溃接管: 上滚一行画红底横幅, 并切换为普通属性继续输出详情.
pub(crate) fn panic_reclaim() {
    if !is_active() {
        return;
    }
    let Some(mut s) = SCREEN.try_lock() else {
        return;
    };
    let base = base_ptr();
    s.newline(base);
    s.attr = ATTR_PANIC;
    for ch in b"*** KERNEL PANIC ***" {
        s.put_char(base, *ch);
    }
    s.newline(base);
    s.attr = ATTR_NORMAL;
}

/// panic 详情输出 (与 [`panic_reclaim`] 同契约)
pub(crate) fn panic_write(msg: &str) {
    if !is_active() {
        return;
    }
    let Some(mut s) = SCREEN.try_lock() else {
        return;
    };
    let base = base_ptr();
    for &b in msg.as_bytes() {
        s.put_byte(base, b);
    }
}

#[cfg(test)]
mod tests {
    use super::{ATTR_NORMAL, ATTR_PANIC, CELLS, COLS, ROWS, Screen};

    /// 栈上顶替显存 (4000 字节, 与真实文本显存同形)
    fn fake_screen() -> [u16; CELLS] {
        [0u16; CELLS]
    }

    fn text_at(buf: &[u16; CELLS], row: usize, len: usize) -> alloc::string::String {
        let start = row * COLS;
        buf[start..start + len]
            .iter()
            .map(|c| (*c & 0xFF) as u8 as char)
            .collect()
    }

    #[test]
    fn ascii_lands_in_cells_with_attribute() {
        let mut buf = fake_screen();
        let base = buf.as_mut_ptr();
        let mut s = Screen::new();
        for b in b"AB" {
            s.put_byte(base, *b);
        }
        assert_eq!(buf[0], (u16::from(ATTR_NORMAL) << 8) | u16::from(b'A'));
        assert_eq!(buf[1], (u16::from(ATTR_NORMAL) << 8) | u16::from(b'B'));
        assert_eq!((s.x, s.y), (2, 0));
    }

    #[test]
    fn newline_resets_column_and_advances_row() {
        let mut buf = fake_screen();
        let base = buf.as_mut_ptr();
        let mut s = Screen::new();
        for b in b"X\nY" {
            s.put_byte(base, *b);
        }
        assert_eq!(text_at(&buf, 0, 1), "X");
        assert_eq!(text_at(&buf, 1, 1), "Y");
        assert_eq!((s.x, s.y), (1, 1));
    }

    #[test]
    fn full_row_wraps_without_losing_a_cell() {
        let mut buf = fake_screen();
        let base = buf.as_mut_ptr();
        let mut s = Screen::new();
        for _ in 0..=COLS {
            s.put_byte(base, b'z');
        }
        // 第 81 个字符落在第二行首列, 第一行最后一格仍是 z
        assert_eq!(buf[COLS - 1] & 0xFF, u16::from(b'z'));
        assert_eq!(buf[COLS] & 0xFF, u16::from(b'z'));
        assert_eq!((s.x, s.y), (1, 1));
    }

    #[test]
    fn scroll_drops_top_row_and_keeps_bottom_blank() {
        let mut buf = fake_screen();
        let base = buf.as_mut_ptr();
        let mut s = Screen::new();
        // 写满 25 行零一行的首字符, 触发一次滚动
        for row in 0..ROWS {
            s.put_byte(base, b'a' + (row as u8 % 26));
            s.put_byte(base, b'\n');
        }
        s.put_byte(base, b'Z');
        // 原第 1 行 (b) 升到第 0 行; 最后写入的 Z 在末行行首
        assert_eq!(text_at(&buf, 0, 1), "b");
        assert_eq!(text_at(&buf, ROWS - 1, 1), "Z");
        assert_eq!((s.x, s.y), (1, ROWS - 1));
    }

    #[test]
    fn tab_advances_to_next_eight_column_stop() {
        let mut buf = fake_screen();
        let base = buf.as_mut_ptr();
        let mut s = Screen::new();
        for b in b"ab\tc" {
            s.put_byte(base, *b);
        }
        assert_eq!(buf[8] & 0xFF, u16::from(b'c'));
        assert_eq!((s.x, s.y), (9, 0));
    }

    #[test]
    fn non_ascii_utf8_sequence_folds_to_single_placeholder() {
        let mut buf = fake_screen();
        let base = buf.as_mut_ptr();
        let mut s = Screen::new();
        // "中" = E4 B8 AD (三字节) 后接 ASCII 'A'
        for b in "中A".as_bytes() {
            s.put_byte(base, *b);
        }
        assert_eq!(buf[0] & 0xFF, u16::from(b'?'));
        assert_eq!(buf[1] & 0xFF, u16::from(b'A'));
        assert_eq!((s.x, s.y), (2, 0));
    }

    #[test]
    fn backspace_moves_left_and_erases() {
        let mut buf = fake_screen();
        let base = buf.as_mut_ptr();
        let mut s = Screen::new();
        for b in b"AB\x08" {
            s.put_byte(base, *b);
        }
        assert_eq!(buf[1] & 0xFF, u16::from(b' '));
        assert_eq!((s.x, s.y), (1, 0));
    }

    #[test]
    fn panic_banner_uses_red_background() {
        let mut buf = fake_screen();
        let base = buf.as_mut_ptr();
        let mut s = Screen::new();
        for b in b"boot\n" {
            s.put_byte(base, *b);
        }
        s.attr = ATTR_PANIC;
        for ch in b"PANIC" {
            s.put_char(base, *ch);
        }
        let banner_row = 1;
        let cell = buf[banner_row * COLS];
        assert_eq!(cell & 0xFF, u16::from(b'P'));
        assert_eq!((cell >> 8) as u8, ATTR_PANIC);
    }
}
