#![no_std]
#![no_main]

use userlib::sys::{drm, munmap, proc_exit};
use userlib::{print_dec, println, str, sys};

const FONT_DATA: &[u8] = include_bytes!("font8x16.raw");
const GLYPH_W: u32 = 8;
const GLYPH_H: u32 = 16;

#[repr(u8)]
#[derive(Clone, Copy)]
enum PixelFmt {
    RGB565 = 16,
    RGB888 = 24,
    ARGB8888 = 32,
}

/// RGB 颜色分量 (每通道 0-255)
#[derive(Clone, Copy)]
struct Rgb {
    r: u8,
    g: u8,
    b: u8,
}

impl Rgb {
    const fn new(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }
}

struct Terminal {
    fb: &'static mut [u8],
    width: u32,
    height: u32,
    pitch: u32,
    fmt: PixelFmt,
    cols: u32,
    rows: u32,
    cursor_col: u32,
    cursor_row: u32,
    scroll_top: u32,
    line_buf: [u8; 256],
    line_len: usize,
    prompt: &'static str,
}

impl Terminal {
    fn new(fb: &'static mut [u8], width: u32, height: u32, pitch: u32, bpp: u8) -> Self {
        let fmt = match bpp {
            16 => PixelFmt::RGB565,
            24 => PixelFmt::RGB888,
            _ => PixelFmt::ARGB8888,
        };
        let cols = width / GLYPH_W;
        let rows = height / GLYPH_H;
        Self {
            fb,
            width,
            height,
            pitch,
            fmt,
            cols,
            rows,
            cursor_col: 0,
            cursor_row: 0,
            scroll_top: 0,
            line_buf: [0u8; 256],
            line_len: 0,
            prompt: "$ ",
        }
    }

    fn put_pixel(&mut self, x: u32, y: u32, red: u8, green: u8, blue: u8) {
        if x >= self.width || y >= self.height {
            return;
        }
        let off = (y * self.pitch + x * self.fmt as u32 / 8) as usize;
        let fb = &mut self.fb;
        if off + (self.fmt as u32 / 8) as usize > fb.len() {
            return;
        }
        match self.fmt {
            PixelFmt::RGB565 => {
                let v = ((u16::from(red) >> 3) << 11)
                    | ((u16::from(green) >> 2) << 5)
                    | (u16::from(blue) >> 3);
                let bytes = v.to_le_bytes();
                fb[off] = bytes[0];
                fb[off + 1] = bytes[1];
            }
            PixelFmt::RGB888 => {
                fb[off] = blue;
                fb[off + 1] = green;
                fb[off + 2] = red;
            }
            PixelFmt::ARGB8888 => {
                fb[off] = blue;
                fb[off + 1] = green;
                fb[off + 2] = red;
                fb[off + 3] = 255;
            }
        }
    }

    fn fill_rect(&mut self, x: u32, y: u32, width: u32, height: u32, color: Rgb) {
        let start_y = y;
        let end_y = (y + height).min(self.height);
        let start_x = x;
        let end_x = (x + width).min(self.width);
        for py in start_y..end_y {
            for px in start_x..end_x {
                self.put_pixel(px, py, color.r, color.g, color.b);
            }
        }
    }

    fn draw_glyph(&mut self, ch: u8, col: u32, row: u32, fg: Rgb, bg: Rgb) {
        if col >= self.cols || row >= self.rows {
            return;
        }
        let ox = col * GLYPH_W;
        let oy = row * GLYPH_H;
        let glyph_off = ch as usize * GLYPH_H as usize;
        if glyph_off + GLYPH_H as usize > FONT_DATA.len() {
            return;
        }
        for line in 0..GLYPH_H {
            let byte = FONT_DATA[glyph_off + line as usize];
            for bit in 0..GLYPH_W {
                let c = if (byte >> (7 - bit)) & 1 != 0 { fg } else { bg };
                self.put_pixel(ox + bit, oy + line, c.r, c.g, c.b);
            }
        }
    }

    fn clear_screen(&mut self) {
        self.fill_rect(0, 0, self.width, self.height, Rgb::new(20, 20, 28));
    }

    fn clear_line(&mut self, row: u32) {
        if row >= self.rows {
            return;
        }
        let y0 = row * GLYPH_H;
        self.fill_rect(0, y0, self.width, GLYPH_H, Rgb::new(20, 20, 28));
    }

    fn scroll_up_one(&mut self) {
        if self.rows < 2 {
            return;
        }
        let char_height_bytes = (self.pitch * GLYPH_H) as usize;
        for row in 1..self.rows {
            let src = (row * GLYPH_H * self.pitch) as usize;
            let dst = ((row - 1) * GLYPH_H * self.pitch) as usize;
            self.fb.copy_within(src..src + char_height_bytes, dst);
        }
        self.clear_line(self.rows - 1);
    }

    fn newline(&mut self) {
        self.cursor_col = 0;
        self.cursor_row += 1;
        if self.cursor_row >= self.rows {
            self.scroll_up_one();
            self.cursor_row = self.rows - 1;
        }
        self.scroll_top = 0;
    }

    fn putchar(&mut self, ch: u8, fg: Rgb, bg: Rgb) {
        match ch {
            b'\n' => self.newline(),
            b'\r' => self.cursor_col = 0,
            b'\x08' => {
                if self.cursor_col > 0 {
                    self.cursor_col -= 1;
                }
                self.draw_glyph(b' ', self.cursor_col, self.cursor_row, fg, bg);
            }
            _ if ch >= b' ' => {
                if self.cursor_col >= self.cols {
                    self.newline();
                }
                self.draw_glyph(ch, self.cursor_col, self.cursor_row, fg, bg);
                self.cursor_col += 1;
            }
            _ => {}
        }
    }

    fn write_str(&mut self, s: &str, fg: Rgb, bg: Rgb) {
        for &b in s.as_bytes() {
            self.putchar(b, fg, bg);
        }
    }

    fn show_prompt(&mut self) {
        self.write_str(self.prompt, Rgb::new(100, 200, 100), Rgb::new(20, 20, 28));
    }

    fn draw_status_bar(&mut self) {
        let y0 = (self.rows - 1) * GLYPH_H;
        self.fill_rect(0, y0, self.width, GLYPH_H, Rgb::new(50, 50, 70));
        let info = " fbterm v0.2 | Edgine User-Space Terminal ";
        let mut col = 0u32;
        for &b in info.as_bytes() {
            if col < self.cols {
                self.draw_glyph(
                    b,
                    col,
                    self.rows - 1,
                    Rgb::new(180, 180, 200),
                    Rgb::new(50, 50, 70),
                );
                col += 1;
            }
        }
    }

    fn draw_screen(&mut self) {
        self.clear_screen();
        self.draw_status_bar();
        self.cursor_col = 0;
        self.cursor_row = 0;
    }
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    userlib::print("[fbterm] PANIC: ");
    if let Some(loc) = info.location() {
        userlib::print("at ");
        userlib::print(loc.file());
        userlib::print(":");
        print_dec(i64::from(loc.line()));
    }
    userlib::print("\n");
    proc_exit(1);
}

/// 开机横幅: 版本行 + 说明行 + 首个提示符.
fn show_banner(term: &mut Terminal) {
    term.cursor_col = 0;
    term.cursor_row = 0;
    term.write_str(
        "*** Edgine fbterm v0.2 ***",
        Rgb::new(255, 255, 100),
        Rgb::new(20, 20, 28),
    );
    term.newline();
    term.write_str(
        "Keyboard-driven user-space terminal.",
        Rgb::new(180, 180, 200),
        Rgb::new(20, 20, 28),
    );
    term.newline();
    term.newline();
    term.show_prompt();
}

/// fbterm 内建命令派发 (`help` / `clear` / `exit`): 返回 `true` 表示请求退出 REPL.
/// 未识别命令打印提示, 空命令静默忽略.
fn dispatch_command(term: &mut Terminal, cmd: &[u8]) -> bool {
    if cmd == b"help" {
        term.write_str(
            "  help   - Show this message",
            Rgb::new(200, 200, 220),
            Rgb::new(20, 20, 28),
        );
        term.newline();
        term.write_str(
            "  clear  - Clear screen",
            Rgb::new(200, 200, 220),
            Rgb::new(20, 20, 28),
        );
        term.newline();
        term.write_str(
            "  exit   - Quit fbterm",
            Rgb::new(200, 200, 220),
            Rgb::new(20, 20, 28),
        );
        term.newline();
        term.write_str(
            "  colors - Show color palette (WIP)",
            Rgb::new(200, 200, 220),
            Rgb::new(20, 20, 28),
        );
        term.newline();
    } else if cmd == b"clear" {
        term.scroll_top = 0;
        term.draw_screen();
        term.cursor_row = 0;
    } else if cmd == b"exit" {
        term.write_str("Goodbye.", Rgb::new(255, 200, 100), Rgb::new(20, 20, 28));
        term.newline();
        return true;
    } else if cmd.is_empty() {
    } else {
        term.write_str(
            "Unknown command. Type 'help'.",
            Rgb::new(255, 150, 150),
            Rgb::new(20, 20, 28),
        );
        term.newline();
    }
    false
}

/// 在 `/dev/dri/card0` 上查询资源、连接器与首选模式.
fn query_mode(fd: i32) -> Option<(u32, u32, drm::DrmModeModeinfo, u32)> {
    let mut res = drm::DrmModeCardRes::default();
    let mut fbs = [0u32; 8];
    let mut crtcs = [0u32; 4];
    let mut connectors = [0u32; 4];
    let mut encoders = [0u32; 4];
    if drm::get_resources(
        fd,
        &mut res,
        &mut fbs,
        &mut crtcs,
        &mut connectors,
        &mut encoders,
    ) < 0
        || res.count_crtcs == 0
        || res.count_connectors == 0
    {
        return None;
    }
    let crtc_id = crtcs[0];
    let connector_id = connectors[0];
    let mut conn = drm::DrmModeGetConnector {
        connector_id,
        ..drm::DrmModeGetConnector::default()
    };
    let mut modes = [drm::DrmModeModeinfo::default(); 8];
    let mut props: [u32; 1] = [0];
    let mut prop_values: [u64; 1] = [0];
    let mut mode_encoders = [0u32; 2];
    if drm::get_connector(
        fd,
        &mut conn,
        &mut modes,
        &mut props,
        &mut prop_values,
        &mut mode_encoders,
    ) < 0
        || conn.count_modes == 0
    {
        return None;
    }
    let count = usize::try_from(conn.count_modes)
        .unwrap_or(modes.len())
        .min(modes.len());
    let mut chosen = modes[0];
    for mode in &modes[..count] {
        if mode.hdisplay == 0 || mode.vdisplay == 0 {
            continue;
        }
        if mode.mode_type & drm::DRM_MODE_TYPE_PREFERRED != 0 {
            chosen = *mode;
            break;
        }
    }
    if chosen.hdisplay == 0 || chosen.vdisplay == 0 {
        return None;
    }
    let mut depth: u64 = 0;
    if drm::get_cap(fd, drm::DRM_CAP_DUMB_PREFERRED_DEPTH, &mut depth) < 0 {
        return None;
    }
    let bpp = u32::try_from(depth).ok()?;
    Some((crtc_id, connector_id, chosen, bpp))
}

/// fbterm 入口: 打开 DRM/KMS 设备 → 创建 dumb buffer 并映射 → REPL 行编辑.
///
/// # Panics
///
/// 内核回报的缓冲尺寸超出 `usize` 时 panic —— 该值来自内核实测几何校验,
/// 正常路径不可达.
#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    println("[fbterm] Starting DRM/KMS user-space terminal...");

    let fd = drm::open_card();
    if fd < 0 {
        println("[fbterm] ERROR: no DRM card device");
        proc_exit(1);
    }
    let Some((crtc_id, connector_id, mode, bpp)) = query_mode(fd) else {
        println("[fbterm] ERROR: no usable DRM display mode");
        let _ = drm::close_card(fd);
        proc_exit(1);
    };
    let fourcc = match bpp {
        16 => drm::DRM_FORMAT_RGB565,
        24 => drm::DRM_FORMAT_RGB888,
        _ => drm::DRM_FORMAT_XRGB8888,
    };
    if drm::set_master(fd) < 0 {
        println("[fbterm] ERROR: SET_MASTER failed");
        let _ = drm::close_card(fd);
        proc_exit(1);
    }
    let width = u32::from(mode.hdisplay);
    let height = u32::from(mode.vdisplay);
    let mut dumb = drm::DrmModeCreateDumb::default();
    if drm::create_dumb(fd, width, height, bpp, &mut dumb) < 0 {
        println("[fbterm] ERROR: CREATE_DUMB failed");
        let _ = drm::drop_master(fd);
        let _ = drm::close_card(fd);
        proc_exit(1);
    }
    let map_addr = drm::map_dumb(fd, dumb.handle, dumb.size);
    if map_addr <= 0 {
        println("[fbterm] ERROR: MAP_DUMB failed");
        let _ = drm::destroy_dumb(fd, dumb.handle);
        let _ = drm::drop_master(fd);
        let _ = drm::close_card(fd);
        proc_exit(1);
    }
    let mut fb_id = 0u32;
    if drm::addfb2(
        fd,
        drm::Addfb2 {
            width,
            height,
            pixel_format: fourcc,
            handle: dumb.handle,
            pitch: dumb.pitch,
            offset: 0,
        },
        &mut fb_id,
    ) < 0
    {
        println("[fbterm] ERROR: ADDFB2 failed");
        let _ = munmap(map_addr.cast_unsigned(), drm::aligned_map_size(dumb.size));
        let _ = drm::destroy_dumb(fd, dumb.handle);
        let _ = drm::drop_master(fd);
        let _ = drm::close_card(fd);
        proc_exit(1);
    }

    let fb_addr = usize::try_from(map_addr).expect("帧缓冲用户映射地址超出 usize");
    let fb_len = usize::try_from(dumb.size).expect("帧缓冲尺寸超出 usize");
    // SAFETY: map_dumb 已把该地址映射为可写 dumb buffer，长度取自内核实测尺寸，
    // 调用期间映射保持有效，退出前在下方统一 munmap.
    let fb_slice = unsafe {
        core::slice::from_raw_parts_mut(core::ptr::with_exposed_provenance_mut(fb_addr), fb_len)
    };

    let mut term = Terminal::new(
        fb_slice,
        width,
        height,
        dumb.pitch,
        u8::try_from(bpp).unwrap_or(32),
    );
    term.draw_screen();
    show_banner(&mut term);

    let connectors = [connector_id];
    if drm::set_crtc(fd, crtc_id, fb_id, &connectors, Some(&mode)) < 0 {
        println("[fbterm] ERROR: SETCRTC failed");
        let _ = drm::rmfb(fd, fb_id);
        let _ = munmap(map_addr.cast_unsigned(), drm::aligned_map_size(dumb.size));
        let _ = drm::destroy_dumb(fd, dumb.handle);
        let _ = drm::drop_master(fd);
        let _ = drm::close_card(fd);
        proc_exit(1);
    }

    run_repl(fd, crtc_id, fb_id, &mut term);

    let _ = drm::rmfb(fd, fb_id);
    let _ = munmap(map_addr.cast_unsigned(), drm::aligned_map_size(dumb.size));
    let _ = drm::destroy_dumb(fd, dumb.handle);
    let _ = drm::drop_master(fd);
    let _ = drm::close_card(fd);
    proc_exit(0);
}

/// fbterm 行编辑与命令 REPL；每次按键后提交同一 dumb buffer 到扫描输出.
fn run_repl(fd: i32, crtc_id: u32, fb_id: u32, term: &mut Terminal) {
    loop {
        let mut c = 0u8;
        let n = sys::read(0, core::slice::from_mut(&mut c));
        if n <= 0 {
            sys::sched_yield();
            continue;
        }

        let mut exiting = false;
        match c {
            b'\n' | b'\r' => {
                term.newline();
                if term.line_len > 0 {
                    let mut cmd_buf = [0u8; 256];
                    let cmd_len = term.line_len;
                    cmd_buf[..cmd_len].copy_from_slice(&term.line_buf[..cmd_len]);
                    term.write_str("> ", Rgb::new(180, 180, 200), Rgb::new(20, 20, 28));
                    for &b in &cmd_buf[..cmd_len] {
                        term.putchar(b, Rgb::new(255, 255, 255), Rgb::new(20, 20, 28));
                    }
                    term.newline();

                    if dispatch_command(term, &cmd_buf[..cmd_len]) {
                        exiting = true;
                    }
                    term.line_len = 0;
                }
                if !exiting {
                    term.show_prompt();
                }
            }
            b'\x7f' | b'\x08' => {
                if term.line_len > 0 {
                    term.line_len -= 1;
                    if term.cursor_col
                        > u32::try_from(term.prompt.len()).expect("提示符长度超出 u32")
                    {
                        term.cursor_col -= 1;
                        term.draw_glyph(
                            b' ',
                            term.cursor_col,
                            term.cursor_row,
                            Rgb::new(255, 255, 255),
                            Rgb::new(20, 20, 28),
                        );
                    }
                }
            }
            ch if ch >= b' ' && term.line_len < 255 => {
                term.line_buf[term.line_len] = ch;
                term.line_len += 1;
                term.putchar(ch, Rgb::new(255, 255, 255), Rgb::new(20, 20, 28));
            }
            _ => {}
        }
        if exiting {
            break;
        }
        // 内核 KMS 在 PAGE_FLIP 时把 dumb buffer 共享页重新提交到扫描输出.
        if drm::page_flip(fd, crtc_id, fb_id, 0, 0) < 0 {
            println("[fbterm] WARN: PAGE_FLIP failed");
        }
    }
}
