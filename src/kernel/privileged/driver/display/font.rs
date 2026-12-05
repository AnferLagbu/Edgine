//! 内嵌位图字体 — 在帧缓冲上绘制字形

#![deny(missing_docs)]

use super::framebuffer::{Color, Framebuffer};

/// 内嵌的 8x16 位图字体 (256 字形, 每字形 16 字节)
const FONT8X16_DATA: &[u8] = include_bytes!("assets/font8x16.raw");

const GLYPH_WIDTH: u32 = 8;
const GLYPH_HEIGHT: u32 = 16;

/// 位图字体 (字形数据 + 字形宽高与字形数元数据)
pub struct Font {
    data: &'static [u8],
    /// 字形高度 (像素)
    pub glyph_height: u32,
    /// 字形宽度 (像素)
    pub glyph_width: u32,
    /// 字形数量
    pub glyph_count: u32,
}

impl Font {
    /// 构造内嵌 8x16 位图字体
    #[must_use]
    pub fn builtin_8x16() -> Self {
        Self {
            data: FONT8X16_DATA,
            glyph_height: GLYPH_HEIGHT,
            glyph_width: GLYPH_WIDTH,
            glyph_count: 256,
        }
    }

    /// 返回字形在指定像素行的位图字节 (bit7 为最左像素).
    ///
    /// 供控制台从 RAM 文本网格做写-only 重绘: 调用方自己决定 fg/bg,
    /// 并负责把空行也铺成背景色。字符或行越界时返回 0 (全背景)。
    #[must_use]
    pub fn glyph_row(&self, ch: char, row: u32) -> u8 {
        let idx = ch as u32;
        if idx >= self.glyph_count || row >= self.glyph_height {
            return 0;
        }
        let offset = (idx * self.glyph_height + row) as usize;
        self.data.get(offset).copied().unwrap_or(0)
    }

    /// 在帧缓冲上绘制一个字符
    ///
    /// 返回绘制后下一个光标位置 (advance width)。
    pub fn render_char(
        &self,
        fb: &mut Framebuffer,
        ch: char,
        x: u32,
        y: u32,
        fg: Color,
        bg: Color,
    ) -> u32 {
        let idx = ch as u32;
        if idx >= self.glyph_count {
            return self.glyph_width;
        }

        let glyph_offset = idx * self.glyph_height;
        let glyph_data =
            &self.data[glyph_offset as usize..(glyph_offset + self.glyph_height) as usize];

        for row in 0..self.glyph_height {
            let byte = glyph_data[row as usize];
            if byte == 0 {
                continue;
            }
            for col in 0..8u32 {
                let px = x + col;
                let py = y + row;
                if (byte >> (7 - col)) & 1 != 0 {
                    fb.set_pixel(px, py, fg);
                } else {
                    fb.set_pixel(px, py, bg);
                }
            }
        }

        self.glyph_width
    }

    /// 在帧缓冲上绘制一行文本
    ///
    /// 遇到换行符 `\n` 时自动换行并继续绘制。
    /// 超出屏幕宽度的字符会被截断。
    pub fn render_text(
        &self,
        fb: &mut Framebuffer,
        text: &str,
        mut x: u32,
        mut y: u32,
        fg: Color,
        bg: Color,
    ) {
        let start_x = x;

        for ch in text.chars() {
            if ch == '\n' {
                x = start_x;
                y += self.glyph_height;
                continue;
            }
            let advance = self.render_char(fb, ch, x, y, fg, bg);
            x += advance;
        }
    }

    /// 带自动换行的文本绘制
    ///
    /// 当 `args.x + glyph_width > args.screen_width` 时自动换到下一行。
    pub fn render_text_wrapped(&self, args: WrappedText<'_>) {
        let WrappedText {
            fb,
            text,
            mut x,
            mut y,
            screen_width,
            fg,
            bg,
        } = args;
        let start_x = x;

        for ch in text.chars() {
            if ch == '\n' {
                x = start_x;
                y += self.glyph_height;
                continue;
            }

            if x + self.glyph_width > screen_width {
                x = start_x;
                y += self.glyph_height;
            }

            let advance = self.render_char(fb, ch, x, y, fg, bg);
            x += advance;
        }
    }
}

/// 带自动换行文本绘制的参数
pub struct WrappedText<'a> {
    /// 目标帧缓冲
    pub fb: &'a mut Framebuffer,
    /// 待绘制文本
    pub text: &'a str,
    /// 起始 x 坐标
    pub x: u32,
    /// 起始 y 坐标
    pub y: u32,
    /// 屏幕宽度 (换行阈值)
    pub screen_width: u32,
    /// 前景色
    pub fg: Color,
    /// 背景色
    pub bg: Color,
}

/// 全局默认字体
use crate::privileged::sync::OnceLock;
static DEFAULT_FONT: OnceLock<Font> = OnceLock::new();

/// 返回全局默认字体 (惰性初始化内嵌 8x16 位图字体)
pub fn default_font() -> &'static Font {
    DEFAULT_FONT.get_or_init(|slot| {
        slot.write(Font::builtin_8x16());
    })
}
