//! GFX-5 测试专用用户态图形探针.
//!
//! 仅在 `SELFTEST_PAYLOAD=1` 且存在 `gfx-uapi` 标记时由 `init-test` fork/exec
//! 启动；不是合成器/图形服务器，也不进入生产镜像。它只使用 `userlib::sys::drm`
//! 薄封装完成 Linux DRM/KMS legacy 控制面最小链路，并驱动三条所有权场景：
//! VT 切走/切回重新 `SET_MASTER`、持有者被 `SIGKILL` 后控制台恢复、以及
//! （测试内核 feature 下）在 GUI 持有显示权时触发 panic 抢占。

#![no_std]
#![no_main]

use userlib::sys::{
    O_RDONLY, POLLIN, PollFd, Timespec, drm, evdev, fork, fs_close, fs_open, ioctl, kill, munmap,
    nanosleep, pipe_create, poll, proc_exit, read, wait_pid_status,
};
use userlib::{print, print_char, print_dec, println};

/// 等待键盘/鼠标事件的最长轮询次数（每轮 poll 200ms，合计约 30s）.
const INPUT_POLL_ROUNDS: u32 = 150;
/// 光标方块边长（像素）.
const CURSOR_SIZE: u32 = 6;

/// 8 位 RGB 颜色.
#[derive(Clone, Copy)]
struct Color {
    red: u8,
    green: u8,
    blue: u8,
}
/// 子进程写回管道表示“已拿到 master 并完成首帧呈现”.
const OWNER_READY_BYTE: u8 = b'R';

/// 失败即打印稳定 step 名并退出；脚本按 `[GFX] FAIL` 立即判红.
fn fail(step: &str) -> ! {
    print("[GFX] FAIL step=");
    print(step);
    print_char(b'\n');
    proc_exit(1);
}

macro_rules! need {
    ($cond:expr, $step:expr) => {
        if !($cond) {
            fail($step);
        }
    };
}

/// 查询到的显示几何与像素格式.
#[derive(Clone, Copy)]
struct DisplayInfo {
    crtc_id: u32,
    connector_id: u32,
    mode: drm::DrmModeModeinfo,
    bpp: u32,
    fourcc: u32,
}

/// 可写像素画布；映射区间在整个进程生命周期内保持有效，退出前统一 munmap.
struct Canvas {
    buf: &'static mut [u8],
    width: u32,
    height: u32,
    pitch: u32,
    bpp: u32,
    fourcc: u32,
}

impl Canvas {
    fn new(
        addr: u64,
        size: u64,
        width: u32,
        height: u32,
        pitch: u32,
        bpp: u32,
        fourcc: u32,
    ) -> Option<Self> {
        let addr_usize = usize::try_from(addr).ok()?;
        let len = usize::try_from(size).ok()?;
        if addr_usize == 0 || len == 0 {
            return None;
        }
        // SAFETY: addr/size 来自成功的 map_dumb（MAP_SHARED + PROT_READ|PROT_WRITE），
        // 映射长度覆盖 dumb buffer；本进程退出前保持映射，画布只在探针单线程使用.
        let buf = unsafe {
            core::slice::from_raw_parts_mut(core::ptr::with_exposed_provenance_mut(addr_usize), len)
        };
        Some(Self {
            buf,
            width,
            height,
            pitch,
            bpp,
            fourcc,
        })
    }

    fn put_pixel(&mut self, col: u32, row: u32, color: Color) {
        if col >= self.width || row >= self.height {
            return;
        }
        let bytes_per_px = self.bpp / 8;
        if bytes_per_px == 0 {
            return;
        }
        let Some(row_off) = usize::try_from(u64::from(row) * u64::from(self.pitch)).ok() else {
            return;
        };
        let Some(col_off) = usize::try_from(u64::from(col) * u64::from(bytes_per_px)).ok() else {
            return;
        };
        let Some(off) = row_off.checked_add(col_off) else {
            return;
        };
        let px_len = usize::try_from(bytes_per_px).unwrap_or(0);
        let Some(dst) = self.buf.get_mut(off..off.saturating_add(px_len)) else {
            return;
        };
        match (self.bpp, self.fourcc) {
            (16, drm::DRM_FORMAT_RGB565) => {
                let value = (u16::from(color.red >> 3) << 11)
                    | (u16::from(color.green >> 2) << 5)
                    | u16::from(color.blue >> 3);
                dst.copy_from_slice(&value.to_le_bytes());
            }
            (24, drm::DRM_FORMAT_RGB888) => {
                dst[0] = color.blue;
                dst[1] = color.green;
                dst[2] = color.red;
            }
            (32, drm::DRM_FORMAT_XRGB8888) => {
                dst[0] = color.blue;
                dst[1] = color.green;
                dst[2] = color.red;
                dst[3] = 0xff;
            }
            _ => {}
        }
    }

    fn fill_rect(&mut self, left: u32, top: u32, width: u32, height: u32, color: Color) {
        let right = left.saturating_add(width).min(self.width);
        let bottom = top.saturating_add(height).min(self.height);
        for row in top..bottom {
            for col in left..right {
                self.put_pixel(col, row, color);
            }
        }
    }

    fn fill_all(&mut self, color: Color) {
        let (width, height) = (self.width, self.height);
        self.fill_rect(0, 0, width, height, color);
    }

    fn draw_cursor(&mut self, x: u32, y: u32) {
        self.fill_rect(
            x,
            y,
            CURSOR_SIZE,
            CURSOR_SIZE,
            Color {
                red: 0xff,
                green: 0xff,
                blue: 0xff,
            },
        );
    }
}

/// 每个 dumb buffer 的清理元数据.
#[derive(Clone, Copy, Default)]
struct Frame {
    handle: u32,
    fb_id: u32,
    map_addr: u64,
    size: u64,
    pitch: u32,
}

/// 查询资源、连接器与首选模式，并按首选深度确定 fourcc.
fn query_display(fd: i32) -> Option<DisplayInfo> {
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
    ) != 0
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
    let mut props = [0u32; 1];
    let mut prop_values = [0u64; 1];
    let mut mode_encoders = [0u32; 2];
    if drm::get_connector(
        fd,
        &mut conn,
        &mut modes,
        &mut props,
        &mut prop_values,
        &mut mode_encoders,
    ) != 0
        || conn.count_modes == 0
    {
        return None;
    }
    let count = usize::try_from(conn.count_modes)
        .unwrap_or(0)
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
    if drm::get_cap(fd, drm::DRM_CAP_DUMB_PREFERRED_DEPTH, &mut depth) != 0 {
        return None;
    }
    let bpp = u32::try_from(depth).ok()?;
    let fourcc = match bpp {
        16 => drm::DRM_FORMAT_RGB565,
        24 => drm::DRM_FORMAT_RGB888,
        _ => drm::DRM_FORMAT_XRGB8888,
    };
    Some(DisplayInfo {
        crtc_id,
        connector_id,
        mode: chosen,
        bpp,
        fourcc,
    })
}

/// 创建一个 dumb buffer 并映射，返回 cleanup 元数据.
fn alloc_frame(fd: i32, info: &DisplayInfo) -> Result<Frame, &'static str> {
    let width = u32::from(info.mode.hdisplay);
    let height = u32::from(info.mode.vdisplay);
    let mut dumb = drm::DrmModeCreateDumb::default();
    if drm::create_dumb(fd, width, height, info.bpp, &mut dumb) != 0 {
        return Err("create_dumb");
    }
    let map_addr = drm::map_dumb(fd, dumb.handle, dumb.size);
    if map_addr <= 0 {
        let _ = drm::destroy_dumb(fd, dumb.handle);
        return Err("map_dumb");
    }
    let mut fb_id = 0u32;
    if drm::addfb2(
        fd,
        drm::Addfb2 {
            width,
            height,
            pixel_format: info.fourcc,
            handle: dumb.handle,
            pitch: dumb.pitch,
            offset: 0,
        },
        &mut fb_id,
    ) != 0
    {
        let _ = munmap(map_addr.cast_unsigned(), drm::aligned_map_size(dumb.size));
        let _ = drm::destroy_dumb(fd, dumb.handle);
        return Err("addfb2");
    }
    Ok(Frame {
        handle: dumb.handle,
        fb_id,
        map_addr: map_addr.cast_unsigned(),
        size: dumb.size,
        pitch: dumb.pitch,
    })
}

fn canvas_for(frame: &Frame, info: &DisplayInfo) -> Option<Canvas> {
    Canvas::new(
        frame.map_addr,
        frame.size,
        u32::from(info.mode.hdisplay),
        u32::from(info.mode.vdisplay),
        frame.pitch,
        info.bpp,
        info.fourcc,
    )
}

fn sleep_ms(ms: i64) {
    let req = Timespec {
        tv_sec: ms / 1000,
        tv_nsec: (ms % 1000) * 1_000_000,
    };
    let _ = nanosleep(&req);
}

/// 读入一条 evdev 事件；超时/短读返回 `None`.
fn read_evdev(fd: i32, timeout_ms: i32) -> Option<evdev::InputEvent> {
    let mut pfd = [PollFd {
        fd,
        events: POLLIN,
        revents: 0,
    }];
    if poll(&mut pfd, timeout_ms) <= 0 || (pfd[0].revents & POLLIN) == 0 {
        return None;
    }
    let mut raw = [0u8; evdev::INPUT_EVENT_SIZE];
    let n = read(fd, &mut raw);
    if usize::try_from(n).ok()? != raw.len() {
        return None;
    }
    evdev::InputEvent::decode(&raw)
}

/// 阻塞等待指定按键按下（只认 `value == 1` 的键按下事件）.
#[cfg(target_arch = "x86_64")]
fn wait_key_press(fd: i32, code: u16) -> bool {
    for _ in 0..INPUT_POLL_ROUNDS {
        let Some(ev) = read_evdev(fd, 200) else {
            continue;
        };
        if ev.ev_type == evdev::EV_KEY && ev.code == code && ev.value == 1 {
            return true;
        }
    }
    false
}

/// 通过 `EVIOCGBIT(0, 8)` 判断输入设备是否声明了 `EV_REL` 轴（鼠标）.
fn evdev_has_rel(fd: i32) -> bool {
    let mut bits = [0u8; 8];
    let len = u32::try_from(bits.len()).unwrap_or(8);
    let cmd = evdev::eviocgbits(0, len);
    let rc = ioctl(
        fd,
        u64::from(cmd),
        core::ptr::from_mut(&mut bits).cast::<u8>() as u64,
    );
    rc > 0 && (u32::from(bits[0]) & (1u32 << u32::from(evdev::EV_REL))) != 0
}

/// 打开前两个输入节点并按能力区分键盘/鼠标.
///
/// `eventN` 编号由驱动注册顺序决定：x86 PS/2 是键盘→鼠标，aarch64
/// virtio-mmio 槽位枚举则可能先发现鼠标，因此不能按固定编号硬编码.
fn open_input_pair() -> (i32, i32) {
    let first = fs_open(b"/dev/input/event0\0", O_RDONLY, 0);
    let second = fs_open(b"/dev/input/event1\0", O_RDONLY, 0);
    need!(first >= 0 && second >= 0, "input_open");
    let first_mouse = evdev_has_rel(first);
    let second_mouse = evdev_has_rel(second);
    need!(first_mouse != second_mouse, "input_classify");
    if first_mouse {
        (second, first)
    } else {
        (first, second)
    }
}

/// 输入场景：同时等待键盘 `KEY_K` 与鼠标相对移动，更新光标后回写帧.
fn input_scenario(fd: i32, info: &DisplayInfo, frame_b: &Frame, canvas: &mut Canvas) -> i32 {
    let (kbd, mouse) = open_input_pair();
    println("[GFX] INPUT-READY");

    let width = u32::from(info.mode.hdisplay);
    let height = u32::from(info.mode.vdisplay);
    let max_x = width.saturating_sub(CURSOR_SIZE);
    let max_y = height.saturating_sub(CURSOR_SIZE);
    let old_x = max_x / 2;
    let old_y = max_y / 2;
    let mut x = old_x;
    let mut y = old_y;
    let mut key_seen = false;
    let mut mouse_seen = false;
    for _ in 0..INPUT_POLL_ROUNDS {
        let mut pfds = [
            PollFd {
                fd: kbd,
                events: POLLIN,
                revents: 0,
            },
            PollFd {
                fd: mouse,
                events: POLLIN,
                revents: 0,
            },
        ];
        let rc = poll(&mut pfds, 200);
        if rc <= 0 {
            continue;
        }
        if (pfds[0].revents & POLLIN) != 0
            && let Some(ev) = read_evdev(kbd, 0)
            && ev.ev_type == evdev::EV_KEY
            && ev.code == evdev::KEY_K
            && ev.value == 1
        {
            key_seen = true;
            x = x.saturating_add(8).min(max_x);
        }
        if (pfds[1].revents & POLLIN) != 0
            && let Some(ev) = read_evdev(mouse, 0)
        {
            if ev.ev_type == evdev::EV_REL && ev.code == evdev::REL_X && ev.value != 0 {
                mouse_seen = true;
                x = apply_rel(x, ev.value, max_x);
            }
            if ev.ev_type == evdev::EV_REL && ev.code == evdev::REL_Y && ev.value != 0 {
                mouse_seen = true;
                y = apply_rel(y, ev.value, max_y);
            }
        }
        if key_seen && mouse_seen {
            break;
        }
    }
    let _ = fs_close(mouse);
    need!(key_seen && mouse_seen, "input_events");

    // 清掉旧光标（背景为纯绿），再在更新后的位置绘制白色光标并提交.
    canvas.fill_rect(
        old_x,
        old_y,
        CURSOR_SIZE,
        CURSOR_SIZE,
        Color {
            red: 0,
            green: 0xff,
            blue: 0,
        },
    );
    canvas.draw_cursor(x, y);
    need!(
        drm::page_flip(fd, info.crtc_id, frame_b.fb_id, 0, 0) == 0,
        "input_flip"
    );
    print("[GFX] CURSOR x=");
    print_dec(i64::from(x));
    print(" y=");
    print_dec(i64::from(y));
    print_char(b'\n');
    println("[GFX] INPUT");
    kbd
}

fn apply_rel(pos: u32, delta: i32, max: u32) -> u32 {
    if delta >= 0 {
        pos.saturating_add(u32::try_from(delta).unwrap_or(0))
            .min(max)
    } else {
        let back = delta.unsigned_abs();
        pos.saturating_sub(back)
    }
}

/// 子进程：独立拿 master、创建并呈现青色帧，然后停住等待被 SIGKILL.
fn owner_child(write_fd: i32) -> ! {
    let fd = drm::open_card();
    if fd < 0 {
        proc_exit(2);
    }
    let Some(info) = query_display(fd) else {
        proc_exit(2);
    };
    if drm::set_master(fd) != 0 {
        proc_exit(2);
    }
    let Ok(frame) = alloc_frame(fd, &info) else {
        proc_exit(2);
    };
    let Some(mut canvas) = canvas_for(&frame, &info) else {
        proc_exit(2);
    };
    canvas.fill_all(Color {
        red: 0,
        green: 0xff,
        blue: 0xff,
    });
    let connectors = [info.connector_id];
    if drm::set_crtc(fd, info.crtc_id, frame.fb_id, &connectors, Some(&info.mode)) != 0 {
        proc_exit(2);
    }
    let byte = [OWNER_READY_BYTE];
    if userlib::sys::write(write_fd, &byte) != 1 {
        proc_exit(2);
    }
    let _ = fs_close(write_fd);
    loop {
        sleep_ms(200);
    }
}

/// 父进程验证：子进程被 SIGKILL 后 master 自动释放、其 FB 自动回收.
fn owner_kill_scenario(expected_fbs: u32) {
    let mut pipe_fds = [0i32; 2];
    need!(pipe_create(&mut pipe_fds) == 0, "owner_pipe");
    let child = fork();
    if child == 0 {
        let _ = fs_close(pipe_fds[0]);
        owner_child(pipe_fds[1]);
    }
    let Ok(child_pid) = i32::try_from(child) else {
        fail("owner_fork");
    };
    let _ = fs_close(pipe_fds[1]);
    let mut ready = [0u8; 1];
    let n = read(pipe_fds[0], &mut ready);
    let _ = fs_close(pipe_fds[0]);
    need!(n == 1 && ready[0] == OWNER_READY_BYTE, "owner_child_ready");
    println("[GFX] OWNER-READY");
    sleep_ms(150);
    need!(kill(child_pid, 9) == 0, "owner_kill");
    let mut status = 0i32;
    let reaped = wait_pid_status(child_pid, &mut status);
    need!(reaped == i64::from(child_pid), "owner_wait");

    // SIGKILL 路径必须完成 fd 关闭、master 释放与 FB 回收；给退出清理一个短窗口.
    let mut fresh = -1i32;
    let mut released = false;
    for _ in 0..20 {
        sleep_ms(50);
        fresh = drm::open_card();
        if fresh >= 0 && drm::set_master(fresh) == 0 {
            let mut res = drm::DrmModeCardRes::default();
            let mut fbs = [0u32; 8];
            let mut crtcs = [0u32; 4];
            let mut connectors = [0u32; 4];
            let mut encoders = [0u32; 4];
            if drm::get_resources(
                fresh,
                &mut res,
                &mut fbs,
                &mut crtcs,
                &mut connectors,
                &mut encoders,
            ) == 0
                && res.count_fbs == expected_fbs
            {
                let _ = drm::drop_master(fresh);
                released = true;
                break;
            }
            let _ = drm::drop_master(fresh);
        }
        if fresh >= 0 {
            let _ = fs_close(fresh);
            fresh = -1;
        }
    }
    if fresh >= 0 {
        let _ = fs_close(fresh);
    }
    need!(released, "owner_release");
    println("[GFX] OWNER-KILLED");
}

/// 打开卡片并完成 VERSION/CAP/RESOURCES/MODE/MASTER 阶段.
fn init_display(fd: i32) -> DisplayInfo {
    let mut ver = drm::DrmVersion::default();
    let mut name = [0u8; 32];
    let mut date = [0u8; 32];
    let mut desc = [0u8; 64];
    need!(
        drm::drm_version(fd, &mut ver, &mut name, &mut date, &mut desc) == 0,
        "version"
    );
    need!(
        ver.version_major == 0 && ver.version_minor >= 1 && name[0] != 0,
        "version_fields"
    );
    println("[GFX] VERSION");

    let mut dumb_supported = 0u64;
    need!(
        drm::get_cap(fd, drm::DRM_CAP_DUMB_BUFFER, &mut dumb_supported) == 0 && dumb_supported == 1,
        "cap_dumb"
    );
    println("[GFX] CAP");

    let mut res = drm::DrmModeCardRes::default();
    let mut fbs = [0u32; 8];
    let mut crtcs = [0u32; 4];
    let mut connectors = [0u32; 4];
    let mut encoders = [0u32; 4];
    need!(
        drm::get_resources(
            fd,
            &mut res,
            &mut fbs,
            &mut crtcs,
            &mut connectors,
            &mut encoders,
        ) == 0
            && res.count_crtcs >= 1
            && res.count_connectors >= 1,
        "resources"
    );
    let Some(info) = query_display(fd) else {
        fail("mode");
    };
    println("[GFX] RESOURCES");
    print("[GFX] MODE ");
    print_dec(i64::from(info.mode.hdisplay));
    print_char(b'x');
    print_dec(i64::from(info.mode.vdisplay));
    print_char(b' ');
    print_dec(i64::from(info.bpp));
    print_char(b'\n');
    need!(drm::set_master(fd) == 0, "set_master");
    println("[GFX] MASTER");
    info
}

/// 创建两个 dumb buffer、完成 SETCRTC/翻转事件/vblank 首帧链路.
fn present_initial(fd: i32, info: &DisplayInfo) -> (Frame, Frame, Canvas) {
    let frame_a = match alloc_frame(fd, info) {
        Ok(frame) => frame,
        Err(step) => fail(step),
    };
    let frame_b = match alloc_frame(fd, info) {
        Ok(frame) => frame,
        Err(step) => fail(step),
    };
    println("[GFX] DUMB");
    println("[GFX] ADDFB");

    let Some(mut canvas_a) = canvas_for(&frame_a, info) else {
        fail("canvas_a");
    };
    canvas_a.fill_all(Color {
        red: 0xff,
        green: 0,
        blue: 0,
    });
    let Some(mut canvas_b) = canvas_for(&frame_b, info) else {
        fail("canvas_b");
    };
    canvas_b.fill_all(Color {
        red: 0,
        green: 0xff,
        blue: 0,
    });
    let max_x = u32::from(info.mode.hdisplay).saturating_sub(CURSOR_SIZE);
    let max_y = u32::from(info.mode.vdisplay).saturating_sub(CURSOR_SIZE);
    canvas_b.draw_cursor(max_x / 2, max_y / 2);

    let connectors_slice = [info.connector_id];
    need!(
        drm::set_crtc(
            fd,
            info.crtc_id,
            frame_a.fb_id,
            &connectors_slice,
            Some(&info.mode),
        ) == 0,
        "setcrtc"
    );
    println("[GFX] SETCRTC");

    let flip_ud: u64 = 0x4750_5855_0000_0001;
    need!(
        drm::page_flip(
            fd,
            info.crtc_id,
            frame_b.fb_id,
            drm::DRM_MODE_PAGE_FLIP_EVENT,
            flip_ud,
        ) == 0,
        "page_flip"
    );
    let mut ev_raw = [0u8; drm::DRM_EVENT_VBLANK_SIZE];
    let n = drm::read_event(fd, &mut ev_raw);
    let Some(ev) = drm::decode_vblank_event(&ev_raw[..usize::try_from(n).unwrap_or(0)]) else {
        fail("flip_event");
    };
    need!(
        ev.type_ == drm::DRM_EVENT_FLIP_COMPLETE
            && ev.length == u32::try_from(drm::DRM_EVENT_VBLANK_SIZE).unwrap_or(0)
            && ev.user_data == flip_ud
            && ev.crtc_id == info.crtc_id,
        "flip_event_fields"
    );
    println("[GFX] FLIP");

    // simpledrm 固定模式后端没有 vblank 硬件, UAPI 契约诚实返回 -EINVAL (-22);
    // Bochs/DISPI 后端必须成功返回递增序列. 脚本按显示腿断言对应分支.
    let mut seq = 1u32;
    let vblank_rc = drm::wait_vblank(fd, drm::DRM_VBLANK_RELATIVE, &mut seq, 0);
    if vblank_rc == 0 {
        need!(seq > 0, "vblank_seq");
        println("[GFX] VBLANK");
    } else {
        need!(vblank_rc == -22, "vblank");
        println("[GFX] VBLANK-UNSUPPORTED");
    }
    (frame_a, frame_b, canvas_b)
}

/// 主流程.
fn run_probe() {
    let fd = drm::open_card();
    need!(fd >= 0, "open_card");
    let info = init_display(fd);
    let (frame_a, frame_b, mut canvas_b) = present_initial(fd, &info);
    let connectors_slice = [info.connector_id];

    let kbd = input_scenario(fd, &info, &frame_b, &mut canvas_b);

    #[cfg(target_arch = "x86_64")]
    {
        println("[GFX] VT-READY");
        need!(wait_key_press(kbd, evdev::KEY_R), "vt_key");
        need!(drm::set_master(fd) == 0, "vt_set_master");
        need!(
            drm::set_crtc(
                fd,
                info.crtc_id,
                frame_b.fb_id,
                &connectors_slice,
                Some(&info.mode),
            ) == 0,
            "vt_setcrtc"
        );
        println("[GFX] VT-REACQUIRED");
        need!(wait_key_press(kbd, evdev::KEY_P), "vt_hold_key");
        need!(drm::drop_master(fd) == 0, "vt_drop_master");
    }
    #[cfg(target_arch = "aarch64")]
    {
        need!(drm::drop_master(fd) == 0, "vt_drop_master");
    }
    let _ = fs_close(kbd);

    // 所有权场景: 此时父进程不再持有 master，子进程独立取 master 并被 SIGKILL.
    owner_kill_scenario(2);

    if fs_open(b"/opt/edgine-test/share/gfx-panic\0", O_RDONLY, 0) >= 0 {
        // panic 抢占场景：重新让 GUI 持有 master 与扫描输出，再触发测试内核 panic.
        need!(drm::set_master(fd) == 0, "panic_set_master");
        need!(
            drm::set_crtc(
                fd,
                info.crtc_id,
                frame_b.fb_id,
                &connectors_slice,
                Some(&info.mode),
            ) == 0,
            "panic_setcrtc"
        );
        println("[GFX] PANIC-READY");
        sleep_ms(150);
        println("[GFX] PANIC-TRIGGER");
        let rc = userlib::sys::kgdb_enter();
        print("[GFX] FAIL step=panic_trigger rc=");
        print_dec(rc);
        print_char(b'\n');
        proc_exit(1);
    }

    // 正常收尾: 移除 FB、解除映射、销毁 dumb buffer、释放 master 与关闭 fd.
    let _ = drm::rmfb(fd, frame_b.fb_id);
    let _ = drm::rmfb(fd, frame_a.fb_id);
    let _ = munmap(frame_b.map_addr, drm::aligned_map_size(frame_b.size));
    let _ = munmap(frame_a.map_addr, drm::aligned_map_size(frame_a.size));
    let _ = drm::destroy_dumb(fd, frame_b.handle);
    let _ = drm::destroy_dumb(fd, frame_a.handle);
    let _ = drm::drop_master(fd);
    let _ = drm::close_card(fd);
    println("[GFX] DROP");
    println("[GFX] EXIT");
}
#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    run_probe();
    proc_exit(0);
}

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    print("[GFX] FAIL step=panic\n");
    proc_exit(2);
}
