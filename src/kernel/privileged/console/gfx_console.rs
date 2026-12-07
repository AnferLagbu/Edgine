//! 图形控制台 — 在帧缓冲上模拟文本终端.
//!
//! 通过 PSF 字体在帧缓冲上绘制字符, 支持自动换行/整页上翻与 panic 紧急模式.
//! 控制台本身不持有帧缓冲引用, 每次绘制由调用方传入 `&mut Framebuffer`.
//!
//! ## 真机慢屏与写-only 重绘
//!
//! 真机帧缓冲通常是不可缓存 (UC) MMIO. 在 UC 显存上做「显存 → 显存」的
//! `memmove` 时, 读端是 non-posted, CPU 必须逐字节等待总线往返; 一次整屏
//! 搬移会被拖到数十秒, 屏上表现为一条缓慢下移的扫描条.
//!
//! 因此控制台在 RAM 里维护一份字符网格 (`TextGrid`): 换行到屏底时只在 RAM
//! 内移网格, 然后从网格**写-only**重绘整屏 (行缓冲 + `Framebuffer::write_row_raw`),
//! 绝不再从显存读回像素. 写端是 posted, 代价比读端低一到两个数量级.

#![deny(missing_docs)]

use crate::privileged::driver::{
    Color, Font, Framebuffer, PixelFormat, Rect, colors, current_framebuffer_ops,
};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};

/// 全局紧急/panic 标记 — 当为 true 时，GfxConsole 输出使用 panic 专用配色
pub static PANIC_MODE: AtomicBool = AtomicBool::new(false);

/// 文本网格单元: 字符 + 前景/背景色.
///
/// 字体只有 256 个字形, 控制台也只接收 ASCII 可打印字符, 因此用 `u8` 存字符.
#[derive(Clone, Copy)]
struct Cell {
    ch: u8,
    fg: Color,
    bg: Color,
}

/// RAM 文本网格 — 控制台滚屏的唯一真源.
///
/// 所有字符在落到显存的同时也写入本网格; 翻页时只在本网格内 `copy_within`
/// (RAM 内 memmove, 微秒级), 再从网格写-only 重绘显存. 这样显存只承担写,
/// 不承担读.
struct TextGrid {
    cols: u32,
    rows: u32,
    cells: Vec<Cell>,
    blank: Cell,
}

impl TextGrid {
    #[cfg(test)]
    fn new(cols: u32, rows: u32, fg: Color, bg: Color) -> Self {
        Self::try_new(cols, rows, fg, bg).expect("TextGrid 网格分配失败")
    }

    /// 可失败构造 — 供运行期按需创建的 VT 使用, 避免用户触发的分配失败变成 panic.
    fn try_new(cols: u32, rows: u32, fg: Color, bg: Color) -> Option<Self> {
        let blank = Cell { ch: b' ', fg, bg };
        let len = (cols as usize).checked_mul(rows as usize)?;
        let mut cells = Vec::new();
        cells.try_reserve_exact(len).ok()?;
        cells.resize(len, blank);
        Some(Self {
            cols,
            rows,
            cells,
            blank,
        })
    }

    fn index(&self, x: u32, y: u32) -> Option<usize> {
        if x >= self.cols || y >= self.rows {
            return None;
        }
        Some(y as usize * self.cols as usize + x as usize)
    }

    fn put(&mut self, x: u32, y: u32, ch: u8, fg: Color, bg: Color) {
        if let Some(idx) = self.index(x, y) {
            self.cells[idx] = Cell { ch, fg, bg };
        }
    }

    fn get(&self, x: u32, y: u32) -> Cell {
        self.index(x, y).map_or(self.blank, |idx| self.cells[idx])
    }

    fn clear(&mut self) {
        self.cells.fill(self.blank);
    }

    fn set_blank(&mut self, fg: Color, bg: Color) {
        self.blank = Cell { ch: b' ', fg, bg };
    }

    /// 在 `[top, rows)` 内上移 `lines` 行, 底部 `lines` 行填空白.
    ///
    /// 纯 RAM 操作, 不触碰显存. `lines` 覆盖整个可用区域时等价于清空该区域.
    fn scroll_region(&mut self, top: u32, lines: u32) {
        let top = top.min(self.rows);
        let usable = self.rows - top;
        if usable == 0 || lines == 0 {
            return;
        }
        let cols = self.cols as usize;
        let region_start = top as usize * cols;
        let region_end = self.rows as usize * cols;

        if lines >= usable {
            self.cells[region_start..region_end].fill(self.blank);
            return;
        }

        let src = (top + lines) as usize * cols;
        let len = (usable - lines) as usize * cols;
        self.cells.copy_within(src..src + len, region_start);
        let fill_start = (self.rows - lines) as usize * cols;
        self.cells[fill_start..region_end].fill(self.blank);
    }
}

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
    /// 是否持有可见显示权: `resume` 后为真, `suspend` 后为假.
    ///
    /// 显示权由 `console::DISPLAY_OWNER` 统一裁决, 派发端在令牌不是 `Gfx` 时
    /// 不会把日志送到这里; 本字段只描述后端自己的绘制状态, 决定 `resume` 是否
    /// 需要从 RAM 网格整屏重绘.
    active: bool,
    /// 挂起期间屏幕可能已被其他 owner 改写, `resume` 时必须整屏重绘.
    needs_repaint: bool,
    /// RAM 字符网格 — 翻页的唯一真源.
    grid: TextGrid,
    /// 重绘用的行缓冲, 按最大 4 B/像素预分配.
    row_buf: Vec<u8>,
}

impl GfxConsole {
    /// 以帧缓冲尺寸与字体创建控制台（不持有帧缓冲）
    ///
    /// # Panics
    /// 网格或行缓冲分配失败时 panic; 运行期按需创建 VT 应使用 `Self::try_new`.
    #[must_use]
    pub fn new(width: u32, height: u32, font: &'static Font) -> Self {
        Self::try_new(width, height, font).expect("GfxConsole 缓冲区分配失败")
    }

    /// 可失败构造 — 供运行期按需创建的 VT 使用.
    ///
    /// 网格 (`TextGrid`) 与行缓冲都走 `try_reserve`, 分配失败返回 `None`,
    /// 由调用方 fail-closed 拒绝本次 VT 创建, 不把用户触发的分配失败升级为 panic.
    pub(crate) fn try_new(width: u32, height: u32, font: &'static Font) -> Option<Self> {
        let cols = width / font.glyph_width;
        let rows = height / font.glyph_height;
        if cols == 0 || rows == 0 {
            return None;
        }
        let fg_color = colors::WHITE;
        let bg_color = colors::BLACK;
        let grid = TextGrid::try_new(cols, rows, fg_color, bg_color)?;
        // 4 B/像素覆盖 Argb8888/Bgra8888/Rgbx8888/Xbgr8888 的上限;
        // 16/24 bpp 只用前 width*bpp 字节.
        let row_bytes = (width as usize).checked_mul(4)?;
        let mut row_buf = Vec::new();
        row_buf.try_reserve_exact(row_bytes).ok()?;
        row_buf.resize(row_bytes, 0);
        Some(Self {
            font,
            cursor_x: 0,
            cursor_y: 0,
            cols,
            rows,
            fg_color,
            bg_color,
            top_margin: 0,
            panic_banner_height: 0,
            need_wrap: false,
            active: false,
            needs_repaint: false,
            grid,
            row_buf,
        })
    }

    /// 返回创建同尺寸 VT 所需的几何信息 (宽、高、字体).
    ///
    /// 宽度取行缓冲的实际容量 (原始 framebuffer 宽度), 不能按
    /// `cols * glyph_width` 反推 —— 非 8 像素整数倍的宽度会被截断, 导致新 VT
    /// 的行缓冲短于 framebuffer pitch, `render_row` 会拒绝绘制.
    pub(crate) fn spec(&self) -> (u32, u32, &'static Font) {
        let width = u32::try_from(self.row_buf.len() / 4).unwrap_or(0);
        (width, self.rows * self.font.glyph_height, self.font)
    }

    /// 标记当前屏幕内容不可信, 下一次 `resume` 必须从 RAM 网格整屏重绘.
    ///
    /// 用于新建 VT: 它的网格是空白, 但屏幕仍停留在上一个 VT 的画面.
    pub(crate) fn invalidate(&mut self) {
        self.needs_repaint = true;
    }

    /// 让出可见显示权: 后续 `resume` 需要从 RAM 网格整屏重绘.
    ///
    /// 只改本后端的绘制状态, 不触碰帧缓冲; 显示权令牌由 `console` 模块维护.
    /// panic 接管前调用, 表示正常模式结束.
    pub(crate) fn suspend(&mut self) {
        if self.active {
            self.active = false;
            self.needs_repaint = true;
        }
    }

    /// 接管可见显示权; 若挂起期间屏幕已被改写, 先从 RAM 网格整屏重绘.
    ///
    /// 初始状态 (`active=false`, `needs_repaint=false`) 下调用只置位, 不重绘;
    /// 这样 `display_init` 不会擦掉自检图案, 首次可见内容仍由日志回放写入.
    pub(crate) fn resume(&mut self, fb: &mut Framebuffer) {
        if self.active {
            return;
        }
        if self.needs_repaint {
            self.repaint(fb);
            self.needs_repaint = false;
        }
        self.active = true;
    }

    /// 设置顶部保留边距 (行数, 不超过总行数).
    pub fn set_margin(&mut self, top: u32) {
        self.top_margin = top.min(self.rows);
    }

    /// 设置前景色与背景色.
    pub fn set_colors(&mut self, fg: Color, bg: Color) {
        self.fg_color = fg;
        self.bg_color = bg;
        self.grid.set_blank(fg, bg);
    }

    /// 以背景色清屏并将光标移至顶部边距起始处.
    pub fn clear(&mut self, fb: &mut Framebuffer) {
        if !self.active {
            self.needs_repaint = true;
        }
        self.grid.set_blank(self.fg_color, self.bg_color);
        self.grid.clear();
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
        // 正常模式结束: 若之后有人调 resume, 必须先从网格重绘而不是沿用旧屏.
        self.suspend();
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
        // panic 模式不滚屏, 网格只需与后续 panic 文本保持一致; 清空避免残留.
        self.grid.set_blank(self.fg_color, self.bg_color);
        self.grid.clear();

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

    /// 网格尺寸 `(列, 行)` — `TIOCGWINSZ` 的真实来源.
    #[must_use]
    pub fn size_cells(&self) -> (u32, u32) {
        (self.cols, self.rows)
    }

    /// 当前后端是否持有可见显示权 (即是否该落显存).
    pub(crate) fn is_active(&self) -> bool {
        self.active
    }

    /// 输出单个字符 — 处理换行/回车/制表/退格, 采用 VT 延迟换行.
    ///
    /// 非 active 的后端没有显示权: 只更新 RAM 网格并置 `needs_repaint`,
    /// 显存留给恢复时的整屏重绘 (见 [`Self::putchar_core`]).
    pub fn putchar(&mut self, fb: &mut Framebuffer, ch: char) {
        let allow_scroll = !PANIC_MODE.load(Ordering::Acquire);
        self.putchar_impl(fb, ch, allow_scroll);
    }

    /// 向本后端写字节流 (active 时同时落显存).
    ///
    /// tty 语义是字节流而非 `&str`: 每个字节按 Latin-1 折成字符, 控制字符
    /// 仍由 [`Self::putchar_core`] 解释. 字体只有 ASCII 字形, 高位字节落格
    /// 但通常无字形可见 — 这是 VT 层当前的真实边界, 不在此假装支持 UTF-8.
    pub fn write_bytes(&mut self, fb: &mut Framebuffer, bytes: &[u8]) {
        let allow_scroll = !PANIC_MODE.load(Ordering::Acquire);
        for &b in bytes {
            let backend = if self.active { Some(&mut *fb) } else { None };
            self.putchar_core(backend, char::from(b), allow_scroll);
        }
    }

    /// 只写 RAM 网格的字节流 — 后台 VT 的写路径.
    ///
    /// 形参里**没有**帧缓冲, 因此"后台写不碰显存"由类型保证, 而不是靠调用方
    /// 自觉. 恢复显示时由 `resume` 从网格整屏重绘.
    pub(crate) fn write_bytes_deferred(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.putchar_core(None, char::from(b), true);
        }
    }

    /// 字符输出实现; `allow_scroll=false` 用于 panic 模式与 `panic_write`.
    fn putchar_impl(&mut self, fb: &mut Framebuffer, ch: char, allow_scroll: bool) {
        // 没有显示权就不把帧缓冲交下去: 网格照写, 显存由 resume 的整屏重绘补.
        let backend = if self.active { Some(fb) } else { None };
        self.putchar_core(backend, ch, allow_scroll);
    }

    /// 字符输出核心: `backend = None` 表示只更新 RAM 网格.
    fn putchar_core(
        &mut self,
        mut backend: Option<&mut Framebuffer>,
        ch: char,
        allow_scroll: bool,
    ) {
        if backend.is_none() {
            self.needs_repaint = true;
        }
        match ch {
            '\n' => self.advance_line(backend, allow_scroll),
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
                    self.grid.put(self.cursor_x, self.cursor_y, b' ', fg, bg);
                    if let Some(fb) = backend.as_deref_mut() {
                        self.font.render_char(fb, ' ', px, py, fg, bg);
                    }
                }
                self.need_wrap = false;
            }
            _ => {
                if (ch.is_ascii_graphic() || ch == ' ') && self.cursor_y < self.rows {
                    if self.need_wrap {
                        self.advance_line(backend.as_deref_mut(), allow_scroll);
                    }
                    if self.cursor_y < self.rows {
                        let px = self.cursor_x * self.font.glyph_width;
                        let py = self.cursor_y * self.font.glyph_height;
                        let fg = self.fg_color;
                        let bg = self.bg_color;
                        self.grid
                            .put(self.cursor_x, self.cursor_y, ch as u8, fg, bg);
                        if let Some(fb) = backend {
                            self.font.render_char(fb, ch, px, py, fg, bg);
                        }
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
    fn advance_line(&mut self, backend: Option<&mut Framebuffer>, allow_scroll: bool) {
        self.cursor_x = 0;
        self.need_wrap = false;
        self.cursor_y += 1;
        if allow_scroll && self.cursor_y >= self.rows {
            self.page_up(backend);
        }
    }

    /// 满屏后整页上翻: 保留底部约 3/4 行, 只把最旧的 1/4 顶出屏幕.
    ///
    /// 关键点是**只动 RAM 网格**: 先在 `TextGrid` 内把保留行上移, 再从网格
    /// 写-only 重绘显存. 显存侧只执行写, 不再做「读 + 写」的 `memmove`.
    fn page_up(&mut self, backend: Option<&mut Framebuffer>) {
        let lines = page_shift(self.rows, self.top_margin);
        self.grid.scroll_region(self.top_margin, lines);
        self.cursor_y = self.cursor_y.saturating_sub(lines);
        if self.cursor_y < self.top_margin {
            self.cursor_y = self.top_margin;
        }
        match backend {
            Some(fb) => self.repaint(fb),
            // 后台滚动只改网格; 恢复时整屏重绘即可, 不做增量拼接.
            None => self.needs_repaint = true,
        }
    }

    /// 从 RAM 网格写-only 重绘 `[top_margin, rows)`.
    ///
    /// 每个像素行先在 `row_buf` 里按帧缓冲格式拼好, 再用
    /// `Framebuffer::write_row_raw` 整行写回. 整个过程不读显存.
    fn repaint(&mut self, fb: &mut Framebuffer) {
        let start = self.top_margin.min(self.rows);
        if start >= self.rows {
            return;
        }
        let glyph_h = self.font.glyph_height;
        let glyph_w = self.font.glyph_width as usize;
        let bpp = fb.bytes_per_pixel();
        let format = fb.format();
        let row_len = (self.cols as usize)
            .saturating_mul(glyph_w)
            .saturating_mul(bpp);
        if row_len == 0 || row_len > self.row_buf.len() {
            return;
        }

        for text_row in start..self.rows {
            let base_y = text_row * glyph_h;
            for py in 0..glyph_h {
                build_scanline(
                    &self.grid,
                    self.font,
                    format,
                    text_row,
                    py,
                    bpp,
                    &mut self.row_buf[..row_len],
                );
                fb.write_row_raw(base_y + py, &self.row_buf[..row_len]);
            }
        }
    }

    /// 逐字符输出字符串 (内部委托 `putchar`).
    pub fn write_str(&mut self, fb: &mut Framebuffer, s: &str) {
        for ch in s.chars() {
            self.putchar(fb, ch);
        }
    }
}

/// 把一个文本行的一个像素行拼进 `out` (按帧缓冲像素格式编码).
fn build_scanline(
    grid: &TextGrid,
    font: &Font,
    format: PixelFormat,
    text_row: u32,
    py: u32,
    bpp: usize,
    out: &mut [u8],
) {
    let glyph_w = font.glyph_width as usize;
    for col in 0..grid.cols {
        let cell = grid.get(col, text_row);
        let bits = font.glyph_row(cell.ch as char, py);
        for bit in 0..glyph_w {
            // 当前字体固定 8 像素宽; 位图 bit7 是最左像素.
            let shift = 7usize.saturating_sub(bit);
            let color = if (bits >> shift) & 1 != 0 {
                cell.fg
            } else {
                cell.bg
            };
            let px = col as usize * glyph_w + bit;
            write_pixel(out, px, bpp, color, format);
        }
    }
}

/// 按 `format` 把 `color` 编码到 `out[index]`, 与 `Framebuffer::set_pixel` 同字节序.
fn write_pixel(out: &mut [u8], index: usize, bpp: usize, color: Color, format: PixelFormat) {
    let off = index * bpp;
    if off + bpp > out.len() {
        return;
    }
    match format {
        PixelFormat::Rgb565 => {
            out[off..off + 2].copy_from_slice(&color.to_rgb565().to_le_bytes());
        }
        PixelFormat::Rgb888 => {
            out[off] = color.r;
            out[off + 1] = color.g;
            out[off + 2] = color.b;
        }
        PixelFormat::Bgr888 => {
            out[off] = color.b;
            out[off + 1] = color.g;
            out[off + 2] = color.r;
        }
        PixelFormat::Argb8888 => {
            out[off..off + 4].copy_from_slice(&color.to_argb8888().to_le_bytes());
        }
        PixelFormat::Bgra8888 => {
            let word = (u32::from(color.b) << 24)
                | (u32::from(color.g) << 16)
                | (u32::from(color.r) << 8)
                | u32::from(color.a);
            out[off..off + 4].copy_from_slice(&word.to_le_bytes());
        }
        PixelFormat::Rgbx8888 => {
            let word = u32::from(color.r)
                | (u32::from(color.g) << 8)
                | (u32::from(color.b) << 16)
                | 0xFF00_0000;
            out[off..off + 4].copy_from_slice(&word.to_le_bytes());
        }
        PixelFormat::Xbgr8888 => {
            let word = (u32::from(color.b) << 8)
                | (u32::from(color.r) << 24)
                | (u32::from(color.g) << 16)
                | 0xFF;
            out[off..off + 4].copy_from_slice(&word.to_le_bytes());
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
    use super::{Cell, GfxConsole, TextGrid, build_scanline, page_shift};
    use crate::privileged::driver::{Color, Font, PixelFormat, colors};

    fn fill_rows(grid: &mut TextGrid, ch: u8) {
        for y in 0..grid.rows {
            for x in 0..grid.cols {
                grid.put(x, y, ch, colors::WHITE, colors::BLACK);
            }
        }
    }

    fn row_ch(grid: &TextGrid, y: u32) -> u8 {
        grid.get(0, y).ch
    }

    #[test]
    fn text_grid_put_get_and_clamp() {
        let mut grid = TextGrid::new(3, 2, colors::WHITE, colors::BLACK);
        grid.put(2, 1, b'Z', colors::WHITE, colors::BLACK);
        assert_eq!(grid.get(2, 1).ch, b'Z');
        // 越界写入被忽略, 越界读取返回 blank.
        grid.put(3, 1, b'X', colors::WHITE, colors::BLACK);
        assert_eq!(grid.get(3, 1).ch, b' ');
    }

    #[test]
    fn text_grid_scroll_region_keeps_tail_and_blanks_bottom() {
        let mut grid = TextGrid::new(3, 5, colors::WHITE, colors::BLACK);
        for y in 0..5 {
            for x in 0..3 {
                grid.put(x, y, b'0' + y as u8, colors::WHITE, colors::BLACK);
            }
        }
        grid.scroll_region(1, 2);
        // 顶部边距外不动.
        assert_eq!(row_ch(&grid, 0), b'0');
        // [1, 5) 上移 2 行: 1←3, 2←4, 3/4 清空.
        assert_eq!(row_ch(&grid, 1), b'3');
        assert_eq!(row_ch(&grid, 2), b'4');
        assert_eq!(row_ch(&grid, 3), b' ');
        assert_eq!(row_ch(&grid, 4), b' ');
    }

    #[test]
    fn text_grid_scroll_covering_region_clears_it() {
        let mut grid = TextGrid::new(2, 3, colors::WHITE, colors::BLACK);
        fill_rows(&mut grid, b'A');
        grid.scroll_region(0, 3);
        assert_eq!(row_ch(&grid, 0), b' ');
        assert_eq!(row_ch(&grid, 2), b' ');
    }

    #[test]
    fn text_grid_scroll_zero_lines_is_noop() {
        let mut grid = TextGrid::new(2, 2, colors::WHITE, colors::BLACK);
        fill_rows(&mut grid, b'A');
        grid.scroll_region(0, 0);
        assert_eq!(row_ch(&grid, 0), b'A');
        assert_eq!(row_ch(&grid, 1), b'A');
    }

    #[test]
    fn scanline_fills_background_and_glyph_pixels() {
        let font = Font::builtin_8x16();
        let blank = TextGrid::new(1, 1, colors::WHITE, colors::BLACK);
        let mut out = [0u8; 8 * 4];
        build_scanline(&blank, &font, PixelFormat::Argb8888, 0, 0, 4, &mut out);
        for px in 0..8 {
            let word = u32::from_le_bytes([
                out[px * 4],
                out[px * 4 + 1],
                out[px * 4 + 2],
                out[px * 4 + 3],
            ]);
            assert_eq!(word, colors::BLACK.to_argb8888());
        }

        let mut glyph = TextGrid::new(1, 1, colors::WHITE, colors::BLACK);
        glyph.put(0, 0, b'A', colors::WHITE, colors::BLACK);
        let mut saw_fg = false;
        for py in 0..font.glyph_height {
            build_scanline(&glyph, &font, PixelFormat::Argb8888, 0, py, 4, &mut out);
            for px in 0..8 {
                let word = u32::from_le_bytes([
                    out[px * 4],
                    out[px * 4 + 1],
                    out[px * 4 + 2],
                    out[px * 4 + 3],
                ]);
                assert!(word == colors::WHITE.to_argb8888() || word == colors::BLACK.to_argb8888());
                saw_fg |= word == colors::WHITE.to_argb8888();
            }
        }
        assert!(saw_fg, "字形 'A' 至少应有一个前景像素");
    }

    #[test]
    fn scanline_matches_set_pixel_word_for_32bpp() {
        // 直接复用 set_pixel 的编码表达式, 防止重绘与即时绘制字节序漂移.
        let color = Color::new(0x12, 0x34, 0x56);
        let mut out = [0u8; 4];
        super::write_pixel(&mut out, 0, 4, color, PixelFormat::Rgbx8888);
        let expected = u32::from(color.r)
            | (u32::from(color.g) << 8)
            | (u32::from(color.b) << 16)
            | 0xFF00_0000;
        assert_eq!(out, expected.to_le_bytes());
    }

    #[test]
    fn console_new_builds_grid_with_expected_shape() {
        let font = crate::privileged::driver::display::font::default_font();
        let console = GfxConsole::new(1280, 720, font);
        assert_eq!(console.cols, 160);
        assert_eq!(console.rows, 45);
        assert_eq!(console.grid.cols, 160);
        assert_eq!(console.grid.rows, 45);
        assert_eq!(console.row_buf.len(), 1280 * 4);
    }

    #[test]
    fn page_shift_keeps_three_quarters() {
        assert_eq!(page_shift(37, 0), 9);
        assert_eq!(page_shift(40, 0), 10);
        assert_eq!(page_shift(45, 0), 11);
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

    #[test]
    fn deferred_write_updates_grid_without_framebuffer() {
        // 本测试**没有 Framebuffer**: 后台写路径若还依赖显存, 这里连编译都过不了.
        let font = crate::privileged::driver::display::font::default_font();
        let mut console = GfxConsole::new(1280, 720, font);
        assert!(!console.is_active());
        assert!(!console.needs_repaint);

        console.write_bytes_deferred(b"AB\nC");
        assert_eq!(console.grid.get(0, 0).ch, b'A');
        assert_eq!(console.grid.get(1, 0).ch, b'B');
        assert_eq!(console.grid.get(0, 1).ch, b'C');
        assert_eq!((console.cursor_x, console.cursor_y), (1, 1));
        assert!(console.needs_repaint, "后台写必须置重绘标记");
    }

    #[test]
    fn deferred_write_treats_bytes_literally() {
        // tty 是字节流: 高位字节按 Latin-1 落格, 控制字符仍按 VT 语义解释,
        // 不能被 UTF-8 解码吞掉整段.
        let font = crate::privileged::driver::display::font::default_font();
        let mut console = GfxConsole::new(1280, 720, font);
        console.write_bytes_deferred(b"\x08\x08A");
        assert_eq!(console.grid.get(0, 0).ch, b'A');
        console.write_bytes_deferred(b"\tB");
        assert_eq!(console.grid.get(4, 0).ch, b'B');
    }

    #[test]
    fn cell_is_copy_and_blank_default() {
        let cell = Cell {
            ch: b' ',
            fg: colors::WHITE,
            bg: colors::BLACK,
        };
        let copy = cell;
        assert_eq!(copy.ch, b' ');
    }
}
