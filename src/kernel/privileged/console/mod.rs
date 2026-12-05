pub mod gfx_console;
/// VGA 文本模式兜底控制台 (`0xB8000`) — 仅 x86_64 有该硬件窗口
#[cfg(target_arch = "x86_64")]
pub mod vga_text;

use crate::privileged::driver::Framebuffer;
use core::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
use gfx_console::GfxConsole;

// B04-08: 保留 AtomicPtr 但把 unsafe 解引用集中到单一 with_console 闭包 helper,
// 调用方仅看到 safe API. 闭包保证 null 检查 + 解引用在一处, 避免遗漏悬挂风险.
//
// # 并发约束 (B04-AUDIT-005 #5)
//
// gfx_console 的 3 个公共 API (write/panic_reclaim/panic_write) **当前仅供 BSP
// 单线程 boot 阶段调用**. 多核并发场景下 `with_console` 闭包会同时拿到两个
// `&mut GfxConsole` 引用 → Rust 别名规则 UB. 后续多核 gfx 输出需扩展:
//   1. `GfxConsole` 内部嵌入 `IrqSpinLock<GfxConsole>` 或 `Mutex<GfxConsole>`;
//   2. `with_console` 闭包改为 `&mut IrqSpinLockGuard<GfxConsole>` 参数;
//   3. 删除 `static GFX_CONSOLE_PTR` (锁自管, 不需要 AtomicPtr 间接寻址).
// 当前实现属于"显式单核约束"路径: 调用方契约 + 文档声明, 编译期通过
// `#[cfg(not(target_arch = "smp"))]` 隔离 (若启用 SMP 配置必须重构).
static GFX_CONSOLE_PTR: AtomicPtr<GfxConsole> = AtomicPtr::new(core::ptr::null_mut());

/// SMP 启用后关闭**帧缓冲控制台**的同步镜像.
///
/// `GfxConsole` 目前只有 BSP 单线程 boot 契约; 次核上前必须切断它的访问路径,
/// 否则 `with_console` 会在多核下同时取得两个 `&mut GfxConsole` (别名 UB), 且
/// 每行日志的整屏滚动会在 QEMU TCG 下累积成数 GB 的 guest memmove.
///
/// 射程只到 `GfxConsole`: 门控判在 `with_console` / `with_console_try` 内, 串口与
/// x86_64 的 VGA 文本控制台 (`vga_text`, 自带 `SCREEN` 锁) 在 AP 上线后照常输出,
/// 无帧缓冲的机器上屏上不会停在 SMP 时刻.
static GFX_CONSOLE_SMP_DISABLED: AtomicBool = AtomicBool::new(false);

/// 在启动 AP 之前关闭帧缓冲控制台镜像 (只关 `GfxConsole`; 串口与 VGA 文本控制台不受影响).
pub fn disable_gfx_console_for_smp() {
    GFX_CONSOLE_SMP_DISABLED.store(true, Ordering::Release);
}

/// 初始化图形控制台 —— 绑定到已分配在静态存储中的 `GfxConsole`
///
/// 返回 `true` 表示帧缓冲已注册、控制台完成接管; `false` 表示帧缓冲不可用,
/// 此后 `mirror_line` 会落到文本控制台 (x86_64) 或只剩串口. 调用方据此决定
/// 是否回放接管前的历史日志 —— 接管失败时回放会把已实时显示过的行重复打到
/// 文本控制台上.
///
/// # Safety
///
/// - `console` 必须来自静态存储（`Box::leak` 出品）
/// - 仅调用一次
/// - **必须在 BSP 单线程阶段调用** (AP 未启动). SMP 启动后调用需重新设计见上方并发约束.
pub fn gfx_console_init(console: &'static mut GfxConsole) -> bool {
    GFX_CONSOLE_PTR.store(
        core::ptr::from_mut::<GfxConsole>(console),
        Ordering::Release,
    );
    // 帧缓冲接管后文本显存不再参与输出, 否则每行日志会被写两遍 (其中一遍不可见).
    #[cfg(target_arch = "x86_64")]
    vga_text::supersede();
    // 就绪判据与 `mirror_line` 同源: 控制台指针已设且帧缓冲可取.
    with_console(|_, _| ()).is_some()
}

/// 安全访问 `GfxConsole` (闭包形式).
///
/// 集中处理 console 指针 + 解引用 unsafe, 并在**帧缓冲锁内**取得
/// `&mut Framebuffer` 一并无锁外裸访问地交给闭包. 先判 console 是否已初始化,
/// 未初始化时直接返回 `None` (不触碰帧缓冲锁, 避免 boot 早期 klog 的无效加锁).
///
/// # 单核约束
///
/// 闭包对 `GfxConsole` 的 `&mut` 借用在多核并发下仍会构成别名风险. 限制为
/// BSP 单线程阶段调用。详见模块顶部并发约束注释.
fn with_console<F, R>(f: F) -> Option<R>
where
    F: FnOnce(&mut GfxConsole, &mut Framebuffer) -> R,
{
    if GFX_CONSOLE_SMP_DISABLED.load(Ordering::Acquire) {
        return None;
    }
    let ptr = GFX_CONSOLE_PTR.load(Ordering::Acquire);
    if ptr.is_null() {
        return None;
    }
    let mut guard = crate::privileged::driver::get_framebuffer()?;
    let fb = guard.as_mut()?;
    // SAFETY: 初始化时 gfx_console_init 保证指针来自 `Box::leak` 静态存储;
    //          一旦设置不再重置; 闭包 f 持有唯一借用, **当前仅在 BSP 单线程
    //          boot 阶段调用** (klog_output 串行化 + panic_reclaim 单线程 panic
    //          handler), 不与其它访问并发. SMP 启用后必须重构 (见模块顶部).
    let console = unsafe { &mut *ptr };
    Some(f(console, fb))
}

/// 非阻塞版本的 [`with_console`] — panic 上下文专用.
///
/// panic 可能发生在持有帧缓冲锁的路径内, 阻塞获取会自旋死锁; 锁被占用时返回
/// `None`, 由调用方跳过图形输出 (串口日志仍可用).
fn with_console_try<F, R>(f: F) -> Option<R>
where
    F: FnOnce(&mut GfxConsole, &mut Framebuffer) -> R,
{
    if GFX_CONSOLE_SMP_DISABLED.load(Ordering::Acquire) {
        return None;
    }
    let ptr = GFX_CONSOLE_PTR.load(Ordering::Acquire);
    if ptr.is_null() {
        return None;
    }
    let mut guard = crate::privileged::driver::try_get_framebuffer()?;
    let fb = guard.as_mut()?;
    // SAFETY: 同 `with_console`; panic handler 单线程串行执行, 不与其它访问并发.
    let console = unsafe { &mut *ptr };
    Some(f(console, fb))
}

/// 将内核日志镜像到当前可见控制台（在 `klog_output` 中调用）
///
/// 派发次序: 已建立的帧缓冲控制台 → VGA 文本控制台. 两者互斥 (`gfx_console_init`
/// 会让文本控制台让位), 因此一行日志只会落到其中一处.
///
/// **SMP 边界**: `GFX_CONSOLE_SMP_DISABLED` 只挡帧缓冲这条腿 (判在 `with_console`
/// 内), 本函数不再自查 —— 文本控制台自带 `SCREEN` 锁, AP 上线后仍可继续出字.
pub fn mirror_line(line: &[u8]) {
    let gfx_written = core::str::from_utf8(line)
        .is_ok_and(|s| with_console(|c, fb| c.write_str(fb, s)).is_some());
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
/// 优先使用已存在的 `GfxConsole` 实例; 未建立时退到 VGA 文本控制台, 两者都没有
/// (aarch64 或文本控制台也未接管) 时什么也不做 (至少串口已输出)。
///
/// **单核约束**: panic handler 串行触发, 不与其它 `with_console` 调用并发.
pub fn gfx_console_panic_reclaim(msg: &str) {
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
