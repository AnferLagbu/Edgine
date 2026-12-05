//! 图形控制台 — 在帧缓冲上模拟文本终端.
//!
//! 通过 PSF 字体在帧缓冲上绘制字符, 支持自动换行/整页上翻与 panic 紧急模式.
//! 控制台本身不持有帧缓冲引用, 每次绘制由调用方传入 `&mut Framebuffer`.

#![deny(missing_docs)]

use crate::privileged::driver::{Color, Font, Framebuffer, Rect, colors, current_framebuffer_ops};
use core::sync::atomic::{AtomicBool, Ordering};

/// 全局紧急/panic 标记 — 当为 true 时，GfxConsole 输出使用 panic 专用配色
pub static PANIC_MODE: AtomicBool = AtomicBool::new(false);

/// 图形控制台 — 在帧缓冲上模拟文本终端
///
/// 替代 VGA 文本模式，使用 PSF 字体在帧缓冲上绘制字符。
/// 支持自动换行、整页上翻、以及 panic 紧急模式。
/// 换行采用 VT 风格的延迟换行：光标停在右边界等待下一个可打印字符，避免
/// 一行刚好填满列宽时因随后的 `\n` 多出一个空行。
///
/// ## 双模式设计
///
/// - **正常模式**: 白字黑底，用于内核日志输出
/// - **Panic 模式**: 红底白字横幅 + 详细信息，用于崩溃现场展示
///
/// Panic 模式下：
/// 1. 立即清屏并绘制红色顶部横幅
/// 2. 禁用滚动，保留完整崩溃信息
/// 3. 光标定位到横幅下方，准备输出崩溃详情
///
/// ## 帧缓冲访问
///
/// 控制台**不持有**帧缓冲引用（已移除历史上的 `*mut Framebuffer` 裸指针）。
/// 每次绘制由调用方传入 `&mut Framebuffer`，该引用由 `super::with_console`
/// 在帧缓冲锁内取得，从而消除多处裸指针解引用带来的别名风险。
pub struct GfxConsole {
    font: &'static Font,
    cursor_x: u32,
    cursor_y: u32,
    cols: u32,
    rows: u32,
    fg_color: Color,
    bg_color: Color,
    top_margin: u32,
    panic_banner_height: u32,
    /// 光标停在右边界, 等待下一个可打印字符再折行 (VT 延迟换行).
    need_wrap: bool,
}

impl GfxConsole {
    /// 以帧缓冲尺寸与字体创建控制台（不持有帧缓冲）
    #[must_use]
    pub fn new(width: u32, height: u32, font: &'static Font) -> Self {
        let cols = width / font.glyph_width;
        let rows = height / font.glyph_height;
        Self {
            font,
            cursor_x: 0,
            cursor_y: 0,
            cols,
            rows,
            fg_color: colors::WHITE,
            bg_color: colors::BLACK,
            top_margin: 0,
            panic_banner_height: 0,
            need_wrap: false,
        }
    }

    /// 设置顶部保留边距 (行数, 不超过总行数).
    pub fn set_margin(&mut self, top: u32) {
        self.top_margin = top.min(self.rows);
    }

    /// 设置前景色与背景色.
    pub fn set_colors(&mut self, fg: Color, bg: Color) {
        self.fg_color = fg;
        self.bg_color = bg;
    }

    /// 以背景色清屏并将光标移至顶部边距起始处.
    pub fn clear(&mut self, fb: &mut Framebuffer) {
        let (fb_w, fb_h) = (fb.width(), fb.height());
        // 绘图策略未注册时 fail-quiet 跳过 (启动早期串口日志仍可用)
        if let Some(ops) = current_framebuffer_ops() {
            ops.fill_rect(fb, Rect::new(0, 0, fb_w, fb_h), self.bg_color);
        }
        self.cursor_x = 0;
        self.cursor_y = self.top_margin;
        self.need_wrap = false;
    }

    /// 进入 panic 紧急显示模式
    ///
    /// 在系统崩溃时接管帧缓冲：
    /// 1. 清空整个屏幕为黑色
    /// 2. 在顶部绘制红色横幅 "[ KERNEL PANIC ]"
    /// 3. 显示崩溃消息
    /// 4. 设置光标到横幅下方
    /// 5. 禁用后续滚动，保留崩溃现场
    pub fn panic_reclaim(&mut self, fb: &mut Framebuffer, msg: &str) {
        PANIC_MODE.store(true, Ordering::Release);
        let fb_w = fb.width();
        let fb_h = fb.height();
        let glyph_h = self.font.glyph_height;
        let glyph_w = self.font.glyph_width;

        // 1. 全屏黑色背景
        // 2. 红色横幅条 (2 行高度)
        let banner_rows: u32 = 2;
        let banner_px = banner_rows * glyph_h;
        let banner_rect = Rect::new(0, 0, fb_w, banner_px);
        // 绘图策略未注册时 fail-quiet 跳过 (panic 现场仍保留串口输出)
        if let Some(ops) = current_framebuffer_ops() {
            ops.fill_rect(fb, Rect::new(0, 0, fb_w, fb_h), colors::BLACK);
            ops.fill_rect(fb, banner_rect, Color::new(180, 0, 0));
        }
        self.panic_banner_height = banner_rows;

        // 3. 横幅文字 "[ KERNEL PANIC ]" — 居中放置
        let banner_text = b"[ KERNEL PANIC ]";
        let text_px_w = crate::privileged::glue::low_u32_from_usize(banner_text.len()) * glyph_w;
        let text_x = if fb_w > text_px_w {
            (fb_w - text_px_w) / 2
        } else {
            0
        };
        let text_y = glyph_h / 2; // 垂直居中在条内
        for (i, &ch) in banner_text.iter().enumerate() {
            let px = text_x + crate::privileged::glue::low_u32_from_usize(i) * glyph_w;
            self.font.render_char(
                fb,
                ch as char,
                px,
                text_y,
                colors::WHITE,
                Color::new(180, 0, 0),
            );
        }

        // 4. 横幅下方显示崩溃消息
        self.cursor_x = glyph_w; // 左缩进一个字符
        self.cursor_y = banner_rows + 1;
        self.fg_color = colors::WHITE;
        self.bg_color = colors::BLACK;
        self.top_margin = banner_rows + 1;
        self.need_wrap = false;

        // 5. 输出消息
        self.write_str(fb, msg);
    }

    /// Panic 模式下写入 — 不滚动，直接追加
    pub fn panic_write(&mut self, fb: &mut Framebuffer, s: &str) {
        if !PANIC_MODE.load(Ordering::Acquire) {
            self.write_str(fb, s);
            return;
        }
        // Panic 模式下：不滚动，超出行数则截断
        for ch in s.chars() {
            if self.cursor_y >= self.rows {
                break; // 屏幕已满，停止输出
            }
            self.putchar_no_scroll(fb, ch);
        }
    }

    fn putchar_no_scroll(&mut self, fb: &mut Framebuffer, ch: char) {
        self.putchar_impl(fb, ch, false);
    }

    /// 输出单个字符 — 处理换行/回车/制表/退格, 采用 VT 延迟换行.
    pub fn putchar(&mut self, fb: &mut Framebuffer, ch: char) {
        let allow_scroll = !PANIC_MODE.load(Ordering::Acquire);
        self.putchar_impl(fb, ch, allow_scroll);
    }

    /// 字符输出实现; `allow_scroll=false` 用于 panic 模式与 `panic_write`.
    fn putchar_impl(&mut self, fb: &mut Framebuffer, ch: char, allow_scroll: bool) {
        match ch {
            '\n' => self.advance_line(fb, allow_scroll),
            '\r' => {
                self.cursor_x = 0;
                self.need_wrap = false;
            }
            '\t' => {
                self.need_wrap = false;
                // Linux VT 的 tab 会推进到下一个制表位, 超出右边界时钳到最后列.
                self.cursor_x = ((self.cursor_x + 4) & !3).min(self.cols.saturating_sub(1));
            }
            '\x08' => {
                // Linux VT: 若光标停在右边界等待折行, 退格只取消等待, 不回退一格.
                if !self.need_wrap && self.cursor_x > 0 {
                    self.cursor_x -= 1;
                    let px = self.cursor_x * self.font.glyph_width;
                    let py = self.cursor_y * self.font.glyph_height;
                    let fg = self.fg_color;
                    let bg = self.bg_color;
                    self.font.render_char(fb, ' ', px, py, fg, bg);
                }
                self.need_wrap = false;
            }
            _ => {
                if (ch.is_ascii_graphic() || ch == ' ') && self.cursor_y < self.rows {
                    if self.need_wrap {
                        self.advance_line(fb, allow_scroll);
                    }
                    if self.cursor_y < self.rows {
                        let px = self.cursor_x * self.font.glyph_width;
                        let py = self.cursor_y * self.font.glyph_height;
                        let fg = self.fg_color;
                        let bg = self.bg_color;
                        self.font.render_char(fb, ch, px, py, fg, bg);
                        if self.cursor_x + 1 >= self.cols {
                            self.need_wrap = true;
                        } else {
                            self.cursor_x += 1;
                        }
                    }
                }
            }
        }
    }

    /// 下移一行; 正常模式下越过底部时滚屏, panic 模式只把光标移出屏幕.
    fn advance_line(&mut self, fb: &mut Framebuffer, allow_scroll: bool) {
        self.cursor_x = 0;
        self.need_wrap = false;
        self.cursor_y += 1;
        if allow_scroll && self.cursor_y >= self.rows {
            self.page_up(fb);
        }
    }

    /// 满屏后整页上翻: 保留底部约 3/4 行, 用一次搬移替代逐行搬移.
    ///
    /// 真机帧缓冲通常是不可缓存区间, 一次整屏「读 + 写」以数十毫秒计;
    /// 每来一行就滚动会让启动日志在屏上表现为一条自上而下的扫描条.
    /// 把滚动攒到整页一次, 显存搬移量降到约 1/9.
    fn page_up(&mut self, fb: &mut Framebuffer) {
        self.scroll_up(fb, page_shift(self.rows, self.top_margin));
    }

    fn scroll_up(&mut self, fb: &mut Framebuffer, lines: u32) {
        let glyph_h = self.font.glyph_height;
        let margin_px = self.top_margin * glyph_h;
        // 内存搬移属帧缓冲机制原语, 由 Framebuffer 的安全方法完成 (0 unsafe).
        fb.scroll_rows_up(margin_px, fb.height(), glyph_h * lines);

        self.cursor_y -= lines;
        if self.cursor_y < self.top_margin {
            self.cursor_y = self.top_margin;
        }
    }

    /// 逐字符输出字符串 (内部委托 `putchar`).
    pub fn write_str(&mut self, fb: &mut Framebuffer, s: &str) {
        for ch in s.chars() {
            self.putchar(fb, ch);
        }
    }
}

/// 整页上翻的位移行数: 保留可用区域约 3/4 的行, 只把最旧的 1/4 顶出屏幕.
fn page_shift(rows: u32, top_margin: u32) -> u32 {
    let usable = rows.saturating_sub(top_margin);
    if usable <= 1 {
        return 1;
    }
    let keep = (usable - usable / 4).max(1).min(usable - 1);
    usable - keep
}

#[cfg(test)]
mod tests {
    use super::page_shift;

    #[test]
    fn page_shift_keeps_three_quarters() {
        assert_eq!(page_shift(37, 0), 9);
        assert_eq!(page_shift(40, 0), 10);
    }

    #[test]
    fn page_shift_leaves_top_margin_untouched() {
        assert_eq!(page_shift(37, 2), 8);
    }

    #[test]
    fn page_shift_degrades_to_single_line() {
        assert_eq!(page_shift(1, 0), 1);
        assert_eq!(page_shift(0, 0), 1);
        assert_eq!(page_shift(2, 1), 1);
    }

    #[test]
    fn page_shift_never_exceeds_usable_rows() {
        for rows in 1..=200u32 {
            assert!(page_shift(rows, 0) >= 1);
            assert!(page_shift(rows, 0) < rows.max(2));
        }
    }
}
