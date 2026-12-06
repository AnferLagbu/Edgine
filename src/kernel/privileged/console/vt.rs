//! 虚拟终端 (VT) 层 — 固定 16 个用户槽位, 按需分配屏幕网格.
//!
//! ## 容量与分配
//!
//! - 0 号保留 dummy, 用户可见 VT 为 1..=16; 槽位表固定 17 项, 不做无界扩容.
//! - 启动只创建 VT 1 (内核控制台); 其余 VT 首次切换 / 显式申请时才分配
//!   `GfxConsole` (文本网格 + 行缓冲). 分配走 `try_reserve`, 失败 fail-closed.
//! - 编号在持有期间稳定, 不因分配顺序重排; 当前不在 `switch` 里回收槽位,
//!   后续接入 tty open/close 引用计数后再释放, VT 1 永不释放.
//!
//! ## 显示权
//!
//! 任意时刻只有 active VT 的 `GfxConsole` 处于 `resume` 状态; 切换时旧 VT
//! `suspend` 让出显示, 新 VT `resume` 并按需从自己的 RAM 网格整屏重绘.
//! 所有绘制仍在 `GFX_CONSOLE` 锁内串行, 锁序为 `GFX_CONSOLE` → `GLOBAL_FRAMEBUFFER`.
//!
//! ## 键盘切换
//!
//! PS/2 IRQ 只把目标号写入 `input::PENDING_VT` 并 raise `SoftirqVec::Console`;
//! 真正的切换在 softirq 里执行, 避免在关中断的 IRQ 上下文里搬 3.7 MB 显存.

#![deny(missing_docs)]

use super::gfx_console::GfxConsole;
use crate::privileged::driver::Font;
use crate::privileged::irq::{self, SoftirqVec};
use crate::privileged::sync::OnceLock;

/// 用户可见 VT 的最大编号 (1..=16).
pub(crate) const MAX_VTS: u8 = 16;

/// 槽位总数: 0 号 dummy + 16 个用户 VT.
pub(crate) const VT_SLOTS: usize = MAX_VTS as usize + 1;

/// 创建新 VT 所需的几何信息 (宽、高、字体).
#[derive(Clone, Copy)]
struct VtSpec {
    width: u32,
    height: u32,
    font: &'static Font,
}

/// 启动时由 display 初始化写入; 运行期只读.
static VT_SPEC: OnceLock<VtSpec> = OnceLock::new();

/// 一个 VT 槽位 — 当前只持屏幕后端, 后续 tty 层在此挂输入/输出队列.
struct Vt {
    console: GfxConsole,
}

/// VT 槽位表 — 由 `console::GFX_CONSOLE` 锁托管.
pub(crate) struct VtTable {
    slots: [Option<Vt>; VT_SLOTS],
    active: u8,
}

impl VtTable {
    /// 全空表, active=0 (未认领).
    pub(crate) const fn new() -> Self {
        Self {
            slots: [const { None }; VT_SLOTS],
            active: 0,
        }
    }

    /// 当前 active 的后端; 未初始化或槽位为空时返回 `None`.
    pub(crate) fn active_console(&mut self) -> Option<&mut GfxConsole> {
        let idx = self.active as usize;
        self.slots.get_mut(idx)?.as_mut().map(|vt| &mut vt.console)
    }

    /// 同时取得旧/新 active 后端的可变引用 (槽位不相同时).
    fn pair_mut(&mut self, old: u8, new: u8) -> Option<(&mut GfxConsole, &mut GfxConsole)> {
        if old == new {
            return None;
        }
        let (lo, hi) = if old < new { (old, new) } else { (new, old) };
        let (left, right) = self.slots.split_at_mut(hi as usize);
        let lo_vt = left.get_mut(lo as usize)?.as_mut()?;
        let hi_vt = right.first_mut()?.as_mut()?;
        if old < new {
            Some((&mut lo_vt.console, &mut hi_vt.console))
        } else {
            Some((&mut hi_vt.console, &mut lo_vt.console))
        }
    }
}

/// 把启动控制台装进 VT 1 — 调用方随后经 `with_console(resume)` 认领显示.
///
/// 只做槽位安放, 不取帧缓冲锁; 这样 `display_init` 可以在帧缓冲锁外调用.
pub(crate) fn install_boot(console: GfxConsole) {
    let spec = console.spec();
    let _ = VT_SPEC.set(VtSpec {
        width: spec.0,
        height: spec.1,
        font: spec.2,
    });
    let mut table = super::GFX_CONSOLE.lock();
    table.slots[1] = Some(Vt { console });
    table.active = 1;
}

/// 注册 VT 切换 softirq — 只在启动期调用一次.
pub(crate) fn register_softirq() {
    irq::open_softirq(SoftirqVec::Console, console_softirq);
}

/// 切换到目标 VT; 槽位不存在时按需创建.
///
/// 返回 `false` 表示目标越界、分配失败或帧缓冲不可用; 调用方保持当前 VT.
pub(crate) fn switch(target: u8) -> bool {
    if target == 0 || target > MAX_VTS {
        return false;
    }

    let (exists, already_active) = {
        let table = super::GFX_CONSOLE.lock();
        (
            table.slots[target as usize].is_some(),
            table.active == target,
        )
    };
    if already_active {
        return true;
    }

    if !exists {
        let Some(spec) = VT_SPEC.get().copied() else {
            return false;
        };
        // 分配在 VT 表锁外完成: 内核堆锁 (level 2) 不能在驱动锁 (level 13) 内取.
        let Some(mut console) = GfxConsole::try_new(spec.width, spec.height, spec.font) else {
            return false;
        };
        // 新 VT 网格是空白, 但屏幕还停在上一个 VT: 必须让首次 resume 重绘.
        console.invalidate();
        let mut table = super::GFX_CONSOLE.lock();
        if table.slots[target as usize].is_none() {
            table.slots[target as usize] = Some(Vt { console });
        }
    }

    activate(target)
}

/// 在 VT 表锁内完成 suspend/resume 与 active 切换.
fn activate(target: u8) -> bool {
    let mut table = super::GFX_CONSOLE.lock();
    let old = table.active;
    if old == target {
        return true;
    }
    if old == 0 || table.slots[old as usize].is_none() || table.slots[target as usize].is_none() {
        return false;
    }

    let Some(mut guard) = crate::privileged::driver::get_framebuffer() else {
        return false;
    };
    let Some(fb) = guard.as_mut() else {
        return false;
    };
    {
        let Some((old_console, new_console)) = table.pair_mut(old, target) else {
            return false;
        };
        old_console.suspend();
        new_console.resume(fb);
    }
    table.active = target;
    true
}

/// softirq 入口: 取走 IRQ 侧写入的目标号并执行切换.
fn console_softirq() {
    let Some(target) = crate::privileged::driver::input::take_pending_vt() else {
        return;
    };
    if switch(target) {
        crate::klog_info!(Driver, "[VT] switch: active={}", target);
    } else {
        crate::klog_warn!(Driver, "[VT] switch failed: target={}", target);
    }
}
