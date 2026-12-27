pub mod gfx_console;
/// VGA 文本模式兜底控制台 (`0xB8000`) — 仅 x86_64 有该硬件窗口
#[cfg(target_arch = "x86_64")]
pub mod vga_text;
/// VT 层 — 16 个用户槽位, 按需分配与 active 切换
pub mod vt;

use crate::privileged::driver::{Framebuffer, PixelFormat};
use crate::privileged::mm::{PAGE_SIZE, PhysAddr};
use crate::privileged::sync::IrqSpinLock;
use core::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use gfx_console::GfxConsole;

/// 可见显示权的当前持有者.
///
/// 只区分「图形控制台持有」与「未认领」: 未认领时 `mirror_line` 落 VGA 文本
/// 控制台 / 串口, 这是启动早期和无帧缓冲介质的默认路径. 未来的 VT / KMS 会在
/// 这里扩展更多 owner, 但始终只有一方能写当前 scanout.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum DisplayOwner {
    /// 没有图形控制台认领显示; 日志走文本/串口兜底.
    Unclaimed = 0,
    /// `GfxConsole` 持有 scanout, 日志写入帧缓冲.
    Gfx = 1,
    /// 用户态 DRM master 持有 scanout; 图形控制台挂起、日志不再镜像.
    Gui = 2,
}

/// 显示权令牌 — `GfxConsole` 只有在 `resume` 成功后才会置位.
static DISPLAY_OWNER: AtomicU8 = AtomicU8::new(DisplayOwner::Unclaimed as u8);

/// 当前 GUI 显示权令牌; 0 表示没有 GUI 持有者.
///
/// 令牌值即 DRM master 的 file cookie, `display_gui_claim` 与
/// `display_gui_release` 只认可匹配 cookie 的持有者. 令牌只在
/// `GFX_CONSOLE` 锁内改写（panic 抢占路径为无锁原子标记）.
static GUI_OWNER: AtomicU64 = AtomicU64::new(0);

/// 读取当前显示权持有者.
fn display_owner() -> DisplayOwner {
    match DISPLAY_OWNER.load(Ordering::Acquire) {
        x if x == DisplayOwner::Gfx as u8 => DisplayOwner::Gfx,
        x if x == DisplayOwner::Gui as u8 => DisplayOwner::Gui,
        _ => DisplayOwner::Unclaimed,
    }
}

/// 当前 GUI 显示权令牌 — 没有 GUI 持有显示时返回 `None`.
#[must_use]
pub fn display_gui_owner() -> Option<u64> {
    if display_owner() != DisplayOwner::Gui {
        return None;
    }
    match GUI_OWNER.load(Ordering::Acquire) {
        0 => None,
        cookie => Some(cookie),
    }
}

/// 用户态 GUI 认领显示权 — 挂起图形控制台并停止日志镜像.
///
/// 只有当前处于 `Gfx` 状态且存在 active 控制台时才成功; 已由 `Gui` 或
/// `Unclaimed` 持有时返回 `false`, 不抢占. 成功后在 `GFX_CONSOLE` 锁内
/// 先 suspend 控制台再置令牌, `mirror_line` 在锁内复核 owner, 不会出现
/// 认领竞态下日志写入新画面.
pub fn display_gui_claim(cookie: u64) -> bool {
    if cookie == 0 {
        return false;
    }
    let mut table = GFX_CONSOLE.lock();
    if display_owner() != DisplayOwner::Gfx {
        return false;
    }
    let Some(console) = table.active_console() else {
        return false;
    };
    console.suspend();
    GUI_OWNER.store(cookie, Ordering::Release);
    DISPLAY_OWNER.store(DisplayOwner::Gui as u8, Ordering::Release);
    true
}

/// 释放用户态 GUI 显示权并恢复图形控制台.
///
/// 令牌不匹配（不是当前持有者）时返回 `false` 且不动显示状态. 匹配时清除
/// GUI 令牌并尝试 `resume` active 控制台; 帧缓冲不可用时 owner 退回
/// `Unclaimed` 以保证后续 fail-closed. 返回值只表示“确实由该 cookie 释放”.
pub fn display_gui_release(cookie: u64) -> bool {
    if cookie == 0 {
        return false;
    }
    let mut table = GFX_CONSOLE.lock();
    if display_owner() != DisplayOwner::Gui || GUI_OWNER.load(Ordering::Acquire) != cookie {
        return false;
    }
    let hardware_restored = !crate::privileged::driver::display::bochs::is_active()
        || crate::privileged::driver::display::bochs::restore_boot_mode();
    let resumed = if hardware_restored {
        if let Some(mut guard) = crate::privileged::driver::get_framebuffer() {
            if let Some(fb) = guard.as_mut() {
                if let Some(console) = table.active_console() {
                    console.resume(fb);
                    true
                } else {
                    false
                }
            } else {
                false
            }
        } else {
            false
        }
    } else {
        false
    };
    GUI_OWNER.store(0, Ordering::Release);
    let next_owner = if resumed {
        DisplayOwner::Gfx
    } else {
        DisplayOwner::Unclaimed
    };
    DISPLAY_OWNER.store(next_owner as u8, Ordering::Release);
    true
}

/// 在已持有 `GFX_CONSOLE` 锁时撤销 GUI 持有者（VT 切换路径用）.
///
/// 把 owner 置回 `Gfx`, 由调用方随后 suspend 旧控制台、resume 新控制台.
pub(crate) fn revoke_gui_owner_locked() {
    GUI_OWNER.store(0, Ordering::Release);
    if display_owner() == DisplayOwner::Gui {
        DISPLAY_OWNER.store(DisplayOwner::Gfx as u8, Ordering::Release);
    }
}

/// panic 抢占: 无锁标记 GUI 已暂停, 把显示权交回图形/文本兜底路径.
///
/// panic 上下文不能阻塞等 `GFX_CONSOLE`; 先清 GUI 令牌再 CAS owner, 使随后
/// 到达的 DRM present/release 看到 owner 失配而失败, 不会继续改写 panic 画面.
fn mark_gui_paused() {
    GUI_OWNER.store(0, Ordering::Release);
    let _ = DISPLAY_OWNER.compare_exchange(
        DisplayOwner::Gui as u8,
        DisplayOwner::Gfx as u8,
        Ordering::AcqRel,
        Ordering::Acquire,
    );
}

/// 用户态 GUI 呈现一帧到物理 scanout（CPU 拷贝）.
///
/// 调用方在无锁阶段完成 `AnonShared::snapshot_pages` 并持有对象 `Arc`,
/// 本函数只在 `GFX_CONSOLE` → `GLOBAL_FRAMEBUFFER` 锁内把 `pages` 描述的
/// 缓冲按行拷到显存, 不触碰 `AnonShared.pages` 锁, 不分配堆内存.
///
/// 返回 `false` 表示令牌失配（VT 切换/panic/已释放）、帧缓冲不可用或
/// 尺寸/格式/行距/页表越界; 任何失败都不改写显存.
#[must_use]
pub fn display_gui_present(
    cookie: u64,
    width: u32,
    height: u32,
    pitch: u32,
    format: PixelFormat,
    pages: &[PhysAddr],
) -> bool {
    const CHUNK: usize = 512;
    if cookie == 0 {
        return false;
    }
    let mut table = GFX_CONSOLE.lock();
    if display_owner() != DisplayOwner::Gui || GUI_OWNER.load(Ordering::Acquire) != cookie {
        return false;
    }
    if table.active_console().is_none() {
        return false;
    }
    let Some(mut guard) = crate::privileged::driver::get_framebuffer() else {
        return false;
    };
    let Some(fb) = guard.as_mut() else {
        return false;
    };
    if width != fb.width() || height != fb.height() || format != fb.format() {
        return false;
    }
    let Ok(row_len) = usize::try_from(width)
        .ok()
        .and_then(|w| w.checked_mul(format.bytes_per_pixel()))
        .ok_or(())
    else {
        return false;
    };
    let Ok(pitch_usize) = usize::try_from(pitch) else {
        return false;
    };
    if pitch_usize < row_len {
        return false;
    }
    let Ok(height_usize) = usize::try_from(height) else {
        return false;
    };
    let Some(required) = pitch_usize.checked_mul(height_usize) else {
        return false;
    };
    let Ok(page_bytes) = usize::try_from(PAGE_SIZE) else {
        return false;
    };
    if page_bytes == 0 {
        return false;
    }
    let Some(buf_bytes) = pages.len().checked_mul(page_bytes) else {
        return false;
    };
    if required > buf_bytes {
        return false;
    }

    let mut buf = [0u8; CHUNK];
    for y in 0..height_usize {
        let Some(row_base) = y.checked_mul(pitch_usize) else {
            return false;
        };
        let mut copied = 0usize;
        while copied < row_len {
            let chunk_len = (row_len - copied).min(CHUNK);
            if !crate::privileged::mm::anon_shared::copy_pages_to_slice(
                pages,
                row_base + copied,
                &mut buf[..chunk_len],
            ) {
                return false;
            }
            let Ok(y_u32) = u32::try_from(y) else {
                return false;
            };
            fb.write_row_segment(y_u32, copied, &buf[..chunk_len]);
            copied += chunk_len;
        }
    }
    true
}

/// 用户态最小 KMS 后端呈现一帧到 VRAM 并触发模式设置或硬件 page flip.
///
/// 与 [`display_gui_present`] 共享 `GFX_CONSOLE` → `GLOBAL_FRAMEBUFFER` 锁序：
/// `dimensions` 为 `(width, height, pitch)`；仅在 GUI 令牌匹配且 active 控制台
/// 存在时调用 [`bochs::present_kms`]，由 privileged 层做 DISPI 端口编程与显存块
/// 搬运；任何失败都不改写硬件状态.
///
/// [`bochs::present_kms`]: crate::privileged::driver::display::bochs::present_kms
#[must_use]
pub fn display_gui_present_kms(
    cookie: u64,
    dimensions: (u32, u32, u32),
    format: PixelFormat,
    vram_offset: u64,
    pages: &[PhysAddr],
    modeset: bool,
) -> bool {
    let (width, height, pitch) = dimensions;
    if cookie == 0 || format != PixelFormat::Argb8888 {
        return false;
    }
    let mut table = GFX_CONSOLE.lock();
    if display_owner() != DisplayOwner::Gui || GUI_OWNER.load(Ordering::Acquire) != cookie {
        return false;
    }
    if table.active_console().is_none() {
        return false;
    }
    let Some(mut guard) = crate::privileged::driver::get_framebuffer() else {
        return false;
    };
    let Some(fb) = guard.as_mut() else {
        return false;
    };
    crate::privileged::driver::display::bochs::present_kms(
        fb,
        width,
        height,
        pitch,
        vram_offset,
        pages,
        modeset,
    )
}

// B04-08 / B04-AUDIT-005 #5: 控制台实例放在 `GFX_CONSOLE` 锁里, 锁本身就是访问
// 令牌 —— 只有持有守卫才拿得到 active `GfxConsole`, 因此多核并发下不可能出现两个
// 别名借用. 历史上这里是 `AtomicPtr<GfxConsole>` + unsafe 解引用 + "仅 BSP
// 单线程"的口头契约, 已按模块原定扩展路径 (锁自管, 去掉裸指针) 收敛.
//
// P1 起锁内是 VT 槽位表 (`vt::VtTable`), active 槽位的后端才持有显示权.
//
// # 锁序
//
// `GFX_CONSOLE` 先于 `GLOBAL_FRAMEBUFFER` (先取 VT 表/控制台令牌, 再取帧缓冲锁),
// 两条都登记在 `scripts/lock_class_order.json` 层级 13. 反向路径不存在: display
// 初始化刻意在帧缓冲锁外建控制台, 且持帧缓冲锁的代码不打 klog (会自旋死锁,
// 见 `display::init` 注释).
//
// # panic 路径
//
// `with_console_try` 两把锁都用 try, 拿不到就退文本控制台/串口, 不在 panic
// 上下文自旋. NMI 一类的"锁内再 log"仍不在射程 —— 那需要 Linux `nbcon` 式的
// per-console ownership, 属后续工作.
static GFX_CONSOLE: IrqSpinLock<vt::VtTable> = IrqSpinLock::new(vt::VtTable::new());

/// 初始化图形控制台 —— 把启动控制台装进 VT 1 并认领显示
///
/// 返回 `true` 表示帧缓冲已注册、控制台完成接管; `false` 表示帧缓冲不可用,
/// 此后 `mirror_line` 会落到文本控制台 (x86_64) 或只剩串口. 调用方据此决定
/// 是否回放接管前的历史日志 —— 接管失败时回放会把已实时显示过的行重复打到
/// 文本控制台上.
///
/// 接管分两步: 先把实例装进 VT 1, 再经 `GfxConsole::resume` 取得显示权;
/// 只有 `resume` 成功才置 `DISPLAY_OWNER`, 并让 VGA 文本控制台让位.
/// `resume` 在初始状态只置位不重绘, 因此不会擦掉显示自检图案.
pub fn gfx_console_init(console: GfxConsole) -> bool {
    vt::install_boot(console);
    // 就绪判据与 `mirror_line` 同源: VT 表已有 active 控制台、帧缓冲可取, 且后端 resume 成功.
    let ready = with_console(GfxConsole::resume).is_some();
    if ready {
        DISPLAY_OWNER.store(DisplayOwner::Gfx as u8, Ordering::Release);
        // 键盘 Ctrl+Alt+F1..F12 的切换在 softirq 里执行.
        vt::register_softirq();
        // 帧缓冲接管后文本显存不再参与输出, 否则每行日志会被写两遍 (其中一遍不可见).
        #[cfg(target_arch = "x86_64")]
        vga_text::supersede();
    }
    ready
}

/// 用户可见 VT 的最大编号 (1..=16).
#[must_use]
pub const fn vt_capacity() -> u8 {
    vt::MAX_VTS
}

/// `/dev/tty` 或 `/dev/console` 打开时锁定当前 active VT 的引用.
///
/// 返回本次打开绑定的 VT 编号; 控制台尚未安装时返回 `None`. 调用方必须在
/// 文件对象最后一次关闭时用 [`vt_close`] 归还同一个编号.
#[must_use]
pub fn vt_open() -> Option<u8> {
    vt::acquire_active()
}

/// 归还一次 [`vt_open`] 取得的 VT 引用.
///
/// 非 active 且计数归零的槽位会被回收; VT 1 永不释放.
pub fn vt_close(vt: u8) {
    vt::release(vt);
}

/// 打开**指定** VT 的引用 — `/dev/tty` 绑定会话控制终端时用.
///
/// 返回 `None` 表示编号越界或槽位未分配 (控制终端所在 VT 已被回收); 调用方
/// 按"没有控制终端"处置, 不静默换成别的屏.
#[must_use]
pub fn vt_open_at(vt: u8) -> Option<u8> {
    vt::acquire(vt)
}

/// 只激活已分配的 VT (不做懒分配), 供 `VT_ACTIVATE` ioctl 使用.
///
/// 返回 `false` 表示编号越界、目标未分配或帧缓冲不可用; 当前 VT 保持不变.
#[must_use]
pub fn vt_activate(target: u8) -> bool {
    vt::switch_existing(target)
}

/// 指定 VT 的网格尺寸 `(列, 行)`; 槽位未分配时返回 `None`.
///
/// `TIOCGWINSZ` 的真实来源: 程序按它排版, 返回假值比返回 `ENOTTY` 更有害.
#[must_use]
pub fn vt_geometry(vt: u8) -> Option<(u16, u16)> {
    vt::geometry(vt)
}

/// 指定 VT 的前台进程组; 编号越界返回 `None`, 尚未认领返回 `Some(0)`.
///
/// `TIOCGPGRP` 的真实来源: 前台组是**终端**属性 (Linux `tty->pgrp`), 不是
/// 会话属性 —— 本内核的会话尚未绑定终端, 挂会话上会永远读不到值.
#[must_use]
pub fn vt_fg_pgrp(vt: u8) -> Option<u32> {
    vt::fg_pgrp(vt)
}

/// 设置指定 VT 的前台进程组; 编号越界或 `pgid == 0` 返回 `false`.
///
/// 只记账, 不校验目标组是否存在 —— 准入判定属 `TIOCSPGRP` 策略层.
#[must_use]
pub fn vt_set_fg_pgrp(vt: u8, pgid: u32) -> bool {
    vt::set_fg_pgrp(vt, pgid)
}

/// tty open 时认领前台组 (仅当当前无主).
#[must_use]
pub fn vt_claim_fg_pgrp(vt: u8, pgid: u32) -> bool {
    vt::claim_fg_pgrp(vt, pgid)
}

/// 清空指定 VT 的前台进程组 (会话 leader 退出时的脱挂步骤).
///
/// Linux `disassociate_ctty` 在向 `tty->ctrl.pgrp` 投递 SIGHUP/SIGCONT 之后把该
/// 字段置空; 不清会让已消失会话的组号留在终端上 —— 下一个会话 open 时
/// `vt_claim_fg_pgrp` 的 "无主才写" 判据永远不成立, 且后来者对同一 VT 的前台
/// 投递会打到僵尸组号上.
pub fn vt_clear_fg_pgrp(vt: u8) {
    vt::clear_fg_pgrp(vt);
}

/// 把 VT 认给会话 `sid` 作控制终端; 已有别的会话占用时返回 `false` (不抢占).
#[must_use]
pub fn vt_claim_ct_session(vt: u8, sid: u64) -> bool {
    vt::claim_ct_session(vt, sid)
}

/// 释放 VT 的控制会话归属 — 只清确实是 `sid` 的记录.
pub fn vt_release_ct_session(vt: u8, sid: u64) {
    vt::release_ct_session(vt, sid);
}

/// 当前 active VT 编号; 控制台尚未安装时返回 `None`.
#[must_use]
pub fn active_vt() -> Option<u8> {
    match vt::active() {
        0 => None,
        v => Some(v),
    }
}

/// 向**指定 VT** 写字节流 — `/dev/tty` 的写路径.
///
/// 目标是 open 时绑定的 VT 编号, 不跟随 active 切换: active 的写满速落屏,
/// 后台的只更新 RAM 网格并置 `needs_repaint`, 恢复时整屏重绘. 后台分支拿不到
/// `&mut Framebuffer`, 因此"后台写不碰显存"由类型保证.
///
/// 返回 `false` 表示编号越界、槽位未分配或 active 槽位取不到帧缓冲; 调用方按
/// 写失败处理 (不静默丢弃).
#[must_use]
pub fn vt_write(vt: u8, bytes: &[u8]) -> bool {
    if vt == 0 || vt > vt::MAX_VTS {
        return false;
    }
    let mut table = GFX_CONSOLE.lock();
    let Some(console) = table.slot_console(vt) else {
        return false;
    };
    if !console.is_active() {
        console.write_bytes_deferred(bytes);
        return true;
    }
    let Some(mut guard) = crate::privileged::driver::get_framebuffer() else {
        return false;
    };
    let Some(fb) = guard.as_mut() else {
        return false;
    };
    console.write_bytes(fb, bytes);
    true
}

/// 安全访问 `GfxConsole` (闭包形式).
///
/// 先取控制台锁拿到唯一 `&mut GfxConsole`, 再在**帧缓冲锁内**取得
/// `&mut Framebuffer` 一并无锁外裸访问地交给闭包. 未初始化时直接返回 `None`
/// (不触碰帧缓冲锁, 避免 boot 早期 klog 的无效加锁).
///
/// # 并发
///
/// 任意 CPU 都可调用: 控制台令牌保证互斥, 帧缓冲锁保证画布互斥. 锁序见模块顶部.
fn with_console<F, R>(f: F) -> Option<R>
where
    F: FnOnce(&mut GfxConsole, &mut Framebuffer) -> R,
{
    let mut table = GFX_CONSOLE.lock();
    let console = table.active_console()?;
    let mut guard = crate::privileged::driver::get_framebuffer()?;
    let fb = guard.as_mut()?;
    Some(f(console, fb))
}

/// 非阻塞版本的 [`with_console`] — panic 上下文专用.
///
/// panic 可能发生在持有帧缓冲锁 (或控制台锁) 的路径内, 阻塞获取会自旋死锁;
/// 任一锁被占用时返回 `None`, 由调用方退文本控制台/串口.
fn with_console_try<F, R>(f: F) -> Option<R>
where
    F: FnOnce(&mut GfxConsole, &mut Framebuffer) -> R,
{
    let mut table = GFX_CONSOLE.try_lock()?;
    let console = table.active_console()?;
    let mut guard = crate::privileged::driver::try_get_framebuffer()?;
    let fb = guard.as_mut()?;
    Some(f(console, fb))
}

/// 将内核日志镜像到当前可见控制台（在 `klog_output` 中调用）
///
/// 派发次序: 已认领显示的图形控制台 → VGA 文本控制台. 两者互斥
/// (`gfx_console_init` 只在 `resume` 成功后让文本控制台让位), 因此一行日志
/// 只会落到其中一处.
///
/// **并发**: 任意 CPU 可调用. 帧缓冲这条腿由 `GFX_CONSOLE` 锁串行 (整行原子落屏),
/// 文本这条腿由 `vga_text` 自己的 `SCREEN` 锁串行; 两者都无"仅 BSP"约束.
pub fn mirror_line(line: &[u8]) {
    // GUI 持有时日志不镜像到 scanout, 也不落 VGA 文本控制台.
    if display_owner() == DisplayOwner::Gui {
        return;
    }
    let gfx_written = display_owner() == DisplayOwner::Gfx
        && core::str::from_utf8(line).is_ok_and(|s| {
            with_console(|c, fb| {
                // 锁内复核 owner: 与 display_gui_claim / VT 切换串行, 避免认领
                // 窗口里把日志写进新画面或挂起中的控制台.
                if display_owner() != DisplayOwner::Gfx {
                    return false;
                }
                c.write_str(fb, s);
                true
            })
            .unwrap_or(false)
        });
    #[cfg(target_arch = "x86_64")]
    if !gfx_written {
        vga_text::write_bytes(line);
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = gfx_written;
}

/// Panic 发生时接管可见控制台 — 绘制崩溃横幅并输出消息
///
/// 此函数在 panic handler 中调用，无论是否初始化都尝试接管。
/// 优先使用已存在的 `GfxConsole` 实例; 未建立 (或两把锁被占) 时退到 VGA 文本
/// 控制台, 两者都没有 (aarch64 或文本控制台也未接管) 时什么也不做 (至少串口已输出)。
pub fn gfx_console_panic_reclaim(msg: &str) {
    // panic 无条件抢占: 先标记 GUI 暂停, 再尝试接管显示.
    mark_gui_paused();
    // Bochs KMS 下 GUI 可能已把 Y_OFFSET 指向非零 VRAM 缓冲; 控制台 panic
    // 画面写回 boot 帧缓冲前必须先恢复 boot 模式的扫描起点, 否则新内容落在
    // 不可见偏移上, panic 接管名存实亡.
    #[cfg(target_arch = "x86_64")]
    if crate::privileged::driver::display::bochs::is_active() {
        let _ = crate::privileged::driver::display::bochs::restore_boot_mode();
    }
    if with_console_try(|c, fb| c.panic_reclaim(fb, msg)).is_none() {
        #[cfg(target_arch = "x86_64")]
        vga_text::panic_reclaim();
    }
}

/// Panic 模式下向可见控制台追加崩溃详情
///
/// 在 `gfx_console_panic_reclaim` 之后再调用此函数输出寄存器转储等信息。
///
/// **单核约束**: 见 `gfx_console_panic_reclaim`.
pub fn gfx_console_panic_write(msg: &str) {
    if with_console_try(|c, fb| c.panic_write(fb, msg)).is_none() {
        #[cfg(target_arch = "x86_64")]
        vga_text::panic_write(msg);
    }
}
