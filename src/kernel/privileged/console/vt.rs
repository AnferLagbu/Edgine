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
use crate::privileged::sync::{IrqSpinLock, OnceLock};
use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU16, AtomicU32, AtomicU64, Ordering};

/// 用户可见 VT 的最大编号 (1..=16).
pub(crate) const MAX_VTS: u8 = 16;

/// 槽位总数: 0 号 dummy + 16 个用户 VT.
pub(crate) const VT_SLOTS: usize = MAX_VTS as usize + 1;

/// 当前 active VT 的无锁快照 — 键盘 IRQ 只读此值, 不取 VT 表锁.
static ACTIVE_VT: AtomicU8 = AtomicU8::new(0);

/// 每个 VT 的 tty 打开计数 — open 在 `fs_open` 侧递增, 最后一次 close 递减.
static VT_USERS: [AtomicU16; VT_SLOTS] = [const { AtomicU16::new(0) }; VT_SLOTS];

/// 每个 VT 的前台进程组 (0 = 尚未认领) — tty 作业控制的单一真相源.
///
/// 位置刻意选在**终端**而不是会话: 本内核还没有把会话绑定到具体终端
/// (`TIOCSCTTY` 未接线, 首个用户进程的 sid 为 0), 若把前台组挂在会话上,
/// `TIOCGPGRP` 就只能永远返回 0. 按 VT 记账与 Linux 的 `tty->pgrp` 同位 ——
/// 一个终端一个前台组, `TIOCSPGRP` 显式改, tty open 时若为空则认领打开者.
static VT_FG_PGRP: [AtomicU32; VT_SLOTS] = [const { AtomicU32::new(0) }; VT_SLOTS];

/// 每个 VT 的**控制会话** SID (0 = 无主) — Linux `tty->ctrl.session` 的对位.
///
/// 控制终端归属必须双向记: 会话侧记"我的终端是哪块屏", 终端侧记"这块屏属于哪个
/// 会话". 只记一侧时, 第二个会话可以把已被占用的 VT 认作自己的控制终端 ——
/// 也就是 `TIOCSCTTY` 的"不抢占"无法成立. 两侧都在各自的锁域内用 CAS 落定.
static VT_CT_SESSION: [AtomicU64; VT_SLOTS] = [const { AtomicU64::new(0) }; VT_SLOTS];

/// 每个 VT 是否曾被 tty 打开过 — 只有被打开过的槽位才允许按计数回收.
///
/// 键盘懒创建的 VT 没有 tty 引用时也必须保留其文本网格; 若不区分
/// 「从未打开」与「打开后全部关闭」, 一次切换就会把仍在跑的 shell 用的
/// VT 当成空槽回收.
static VT_EVER_OPENED: [AtomicBool; VT_SLOTS] = [const { AtomicBool::new(false) }; VT_SLOTS];

/// 每个 VT 的输入环容量 (字节).
///
/// 满时丢**新**字节并计数: 键盘是人手速度, 64 字节能吸收一次粘贴级突发;
/// 无界扩容会把 IRQ 路径变成内存分配者, 明确不做.
pub(crate) const VT_INPUT_CAPACITY: usize = 64;

/// 单 VT 的输入环 — 只在关中断临界区内访问.
struct InputRing {
    bytes: [u8; VT_INPUT_CAPACITY],
    head: usize,
    count: usize,
}

impl InputRing {
    const fn new() -> Self {
        Self {
            bytes: [0u8; VT_INPUT_CAPACITY],
            head: 0,
            count: 0,
        }
    }

    /// 追加一字节; 环满返回 `false` (调用方计数丢弃).
    ///
    /// 生产者只有 PS/2 键盘 (x86_64), 非 x86 上环恒空, 只留读侧与 clear.
    #[cfg(target_arch = "x86_64")]
    fn push(&mut self, byte: u8) -> bool {
        if self.count >= VT_INPUT_CAPACITY {
            return false;
        }
        let tail = (self.head + self.count) % VT_INPUT_CAPACITY;
        self.bytes[tail] = byte;
        self.count += 1;
        true
    }

    fn pop(&mut self) -> Option<u8> {
        if self.count == 0 {
            return None;
        }
        let byte = self.bytes[self.head];
        self.head = (self.head + 1) % VT_INPUT_CAPACITY;
        self.count -= 1;
        Some(byte)
    }

    fn clear(&mut self) {
        self.head = 0;
        self.count = 0;
    }
}

/// 按 VT 编号索引的输入环 — 键盘 IRQ 写 active 槽, 读者按绑定号取.
///
/// 与 `GFX_CONSOLE` 分开成一把锁: 键盘 IRQ 不能为了投递一个字节去等整屏
/// 重绘结束, 否则会拉长中断关闭时间.
static VT_INPUT: IrqSpinLock<[InputRing; VT_SLOTS]> =
    IrqSpinLock::new([const { InputRing::new() }; VT_SLOTS]);

/// 向指定 VT 的输入环投递一字节; 越界或环满返回 `false`.
///
/// 供键盘 IRQ 与测试使用. 中断上下文安全 (只取短临界区, 不调调度器).
#[cfg(target_arch = "x86_64")]
pub(crate) fn push_input(vt: u8, byte: u8) -> bool {
    if vt == 0 || vt > MAX_VTS {
        return false;
    }
    let mut rings = VT_INPUT.lock();
    let Some(ring) = rings.get_mut(vt as usize) else {
        return false;
    };
    let ok = ring.push(byte);
    drop(rings);
    // 环满: 丢**新**字节 (fail-closed). 不覆盖旧字节、不扩容 —— 手速达不到
    // 64 字节/中断周期的量级, 真出现说明 IRQ 侧被长时间饿死, 那时该查的是
    // 关中断时长而不是放大缓冲.
    ok
}

/// 向**当前 active** VT 投递一字节; 无 active 控制台时丢弃.
///
/// 键盘 IRQ 的唯一投递入口 — 键位属于当时前台 VT, 这是 Linux `kbd` 的
/// 归属规则 (`console` 层只把字符交给 active 的 vc).
#[cfg(target_arch = "x86_64")]
pub(crate) fn push_input_active(byte: u8) -> bool {
    push_input(active(), byte)
}

/// 从指定 VT 的输入环取一字节; 空环返回 `None`.
///
/// 只有 legacy 单字节接口 (`KeyboardDriver::read_char`) 用它; 非 x86 没有
/// 键盘驱动, 编译期不保留.
#[cfg(target_arch = "x86_64")]
pub(crate) fn pop_input(vt: u8) -> Option<u8> {
    if vt == 0 || vt > MAX_VTS {
        return None;
    }
    let mut rings = VT_INPUT.lock();
    rings.get_mut(vt as usize)?.pop()
}

/// 从 active VT 的输入环取一字节; 供 legacy 字节接口使用.
#[cfg(target_arch = "x86_64")]
pub(crate) fn pop_input_active() -> Option<u8> {
    pop_input(active())
}

/// 批量取字节: 最多填满 `dst`, 返回实际字节数 (0 表示当前无输入).
///
/// 不睡眠 — 阻塞语义由 syscall 层负责 (先返回 `EAGAIN`, 再由调用方重试),
/// 因为 `Inode::read` 在 `OPEN_FILE_TABLE` 自旋锁内执行, 锁内睡眠会死锁.
pub fn read_input(vt: u8, dst: &mut [u8]) -> usize {
    if vt == 0 || vt > MAX_VTS || dst.is_empty() {
        return 0;
    }
    let mut rings = VT_INPUT.lock();
    let Some(ring) = rings.get_mut(vt as usize) else {
        return 0;
    };
    let mut n = 0;
    while n < dst.len() {
        let Some(byte) = ring.pop() else {
            break;
        };
        dst[n] = byte;
        n += 1;
    }
    n
}

/// 指定 VT 是否有待读输入.
pub fn input_pending(vt: u8) -> bool {
    if vt == 0 || vt > MAX_VTS {
        return false;
    }
    let mut rings = VT_INPUT.lock();
    rings
        .get_mut(vt as usize)
        .is_some_and(|ring| ring.count != 0)
}

/// 清空指定 VT 的输入环 — 槽位回收时调用, 避免新 VT 读到上一轮残留.
pub(crate) fn clear_input(vt: u8) {
    if vt == 0 || vt > MAX_VTS {
        return;
    }
    let mut rings = VT_INPUT.lock();
    if let Some(ring) = rings.get_mut(vt as usize) {
        ring.clear();
    }
}

/// 指定 VT 的前台进程组; 编号越界返回 `None`, 尚未认领返回 `Some(0)`.
///
/// 只读一个原子字, 不取 VT 表锁 —— 读路径 (每次 read 都要过作业控制闸门)
/// 不能为一个 u32 去等整屏重绘.
pub(crate) fn fg_pgrp(vt: u8) -> Option<u32> {
    if vt == 0 || vt > MAX_VTS {
        return None;
    }
    Some(VT_FG_PGRP[vt as usize].load(Ordering::Acquire))
}

/// 设置指定 VT 的前台进程组; 编号越界或 `pgid == 0` 返回 `false`.
///
/// 不校验目标进程组是否存在 —— 那是调用方 (`TIOCSPGRP` 策略层) 的职责:
/// 机制层只记账, 策略层负责"组必须在本会话内"之类的准入判定.
pub(crate) fn set_fg_pgrp(vt: u8, pgid: u32) -> bool {
    if vt == 0 || vt > MAX_VTS || pgid == 0 {
        return false;
    }
    VT_FG_PGRP[vt as usize].store(pgid, Ordering::Release);
    true
}

/// tty open 时认领前台组: 只有当前值为 0 (无主) 才写入打开者的进程组.
///
/// Linux `tty_open` 同样把 `tty->pgrp` 设为打开进程的进程组; 之后由
/// `TIOCSPGRP` 显式移交. 槽位未分配 / 已有主时不改, 返回 `false`.
pub(crate) fn claim_fg_pgrp(vt: u8, pgid: u32) -> bool {
    if vt == 0 || vt > MAX_VTS || pgid == 0 {
        return false;
    }
    VT_FG_PGRP[vt as usize]
        .compare_exchange(0, pgid, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
}

/// 清空指定 VT 的前台进程组; 编号越界时静默忽略.
///
/// 与 [`set_fg_pgrp`] 分开, 是因为后者把 `pgid == 0` 当"非法参数"拒绝 — 而
/// 脱挂路径需要的正是"置空"这个动作本身.
pub(crate) fn clear_fg_pgrp(vt: u8) {
    if vt == 0 || vt > MAX_VTS {
        return;
    }
    VT_FG_PGRP[vt as usize].store(0, Ordering::Release);
}

/// 把指定 VT 认给会话 `sid` 作控制终端: 仅当无主**或**已属于同一会话.
///
/// 返回 `true` 表示认领成立 (同一会话重复调用按幂等成功); `false` 表示已被
/// 别的会话占用 —— 调用方按 `EPERM` 上报, 不做抢占.
pub(crate) fn claim_ct_session(vt: u8, sid: u64) -> bool {
    if vt == 0 || vt > MAX_VTS || sid == 0 {
        return false;
    }
    VT_CT_SESSION[vt as usize]
        .compare_exchange(0, sid, Ordering::AcqRel, Ordering::Acquire)
        .map_or_else(|cur| cur == sid, |_| true)
}

/// 释放 VT 的控制会话归属; 只清"确实是 `sid`"的记录, 不误清别人的.
pub(crate) fn release_ct_session(vt: u8, sid: u64) {
    if vt == 0 || vt > MAX_VTS || sid == 0 {
        return;
    }
    let _ =
        VT_CT_SESSION[vt as usize].compare_exchange(sid, 0, Ordering::AcqRel, Ordering::Acquire);
}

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

    /// 指定编号槽位的后端; 越界或未分配时返回 `None`.
    ///
    /// 与 [`Self::active_console`] 分开: 这里按编号取, 供 `/dev/tty` 的绑定
    /// 写路径使用 —— 绑定目标不必是 active.
    pub(crate) fn slot_console(&mut self, vt: u8) -> Option<&mut GfxConsole> {
        self.slots
            .get_mut(vt as usize)?
            .as_mut()
            .map(|slot| &mut slot.console)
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

/// 指定 VT 的网格尺寸 `(列, 行)`; 槽位未分配时返回 `None`.
pub(crate) fn geometry(vt: u8) -> Option<(u16, u16)> {
    if vt == 0 || vt > MAX_VTS {
        return None;
    }
    let table = super::GFX_CONSOLE.lock();
    let slot = table.slots.get(vt as usize)?.as_ref()?;
    let (cols, rows) = slot.console.size_cells();
    Some((u16::try_from(cols).ok()?, u16::try_from(rows).ok()?))
}

/// 当前 active VT 编号; 0 表示控制台尚未安装.
pub(crate) fn active() -> u8 {
    ACTIVE_VT.load(Ordering::Acquire)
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
    VT_EVER_OPENED[1].store(false, Ordering::Release);
    ACTIVE_VT.store(1, Ordering::Release);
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
            // 新槽位从未被 tty 打开; 清掉上一轮回收留下的历史标记.
            VT_EVER_OPENED[target as usize].store(false, Ordering::Release);
        }
    }

    let ok = activate(target);
    if ok {
        reap_free();
    }
    ok
}

/// 只激活已分配的 VT, 不做懒分配 — 供 `VT_ACTIVATE` ioctl 使用.
///
/// 返回 `false` 表示目标越界、未分配或帧缓冲不可用; 调用方保持当前 VT.
pub(crate) fn switch_existing(target: u8) -> bool {
    if target == 0 || target > MAX_VTS {
        return false;
    }
    {
        let table = super::GFX_CONSOLE.lock();
        if table.slots[target as usize].is_none() {
            return false;
        }
    }
    let ok = activate(target);
    if ok {
        reap_free();
    }
    ok
}

/// tty open 时锁定当前 active VT, 返回其编号; 未安装控制台时返回 `None`.
///
/// 计数只在打开期间持有; `/dev/tty` 与 `/dev/console` 的 `DevFsInode`
/// 在最后一次 close/drop 时经 [`release`] 归还.
pub(crate) fn acquire_active() -> Option<u8> {
    // 与 reap_free/activate 共用 VT 表锁: 打开只能绑定 active 槽位, 回收只动
    // 非 active 槽位, 两者因此不会互相把对方刚拿到的引用/槽位抽走.
    let table = super::GFX_CONSOLE.lock();
    let vt = table.active;
    if vt == 0 || vt > MAX_VTS {
        return None;
    }
    let slot = &VT_USERS[vt as usize];
    slot.try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_add(1))
        .ok()?;
    VT_EVER_OPENED[vt as usize].store(true, Ordering::Release);
    Some(vt)
}

/// tty open 时锁定**指定** VT 的引用; 槽位未分配 / 编号越界返回 `None`.
///
/// 与 [`acquire_active`] 分开: `/dev/tty` 若已被会话认作控制终端, 打开的应是
/// 那次认领的屏, 不跟随此后 active 的切换. 槽位存在性检查与计数递增都在
/// 同一把表锁内完成 —— 与 `reap_free` 共用这把锁, 回收只动计数为 0 的槽位,
/// 不会把刚拿到的引用抽走.
pub(crate) fn acquire(vt: u8) -> Option<u8> {
    if vt == 0 || vt > MAX_VTS {
        return None;
    }
    let table = super::GFX_CONSOLE.lock();
    table.slots[vt as usize].as_ref()?;
    let slot = &VT_USERS[vt as usize];
    slot.try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_add(1))
        .ok()?;
    VT_EVER_OPENED[vt as usize].store(true, Ordering::Release);
    Some(vt)
}

/// tty close 时归还引用; 非 active 且计数归零的槽位随后被回收.
pub(crate) fn release(vt: u8) {
    if vt == 0 || vt > MAX_VTS {
        return;
    }
    let slot = &VT_USERS[vt as usize];
    let _ = slot.try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1));
    reap_free();
}

/// 回收非 active、无 tty 引用且非 VT1 的槽位.
///
/// 用 `try_lock`: close/drop 可能发生在已持控制台锁的路径上, 此处宁可
/// 留到下一次切换再回收, 也不在 Drop 中自旋死锁. 被摘出的 `Vt` 在锁外
/// 析构, 避免在驱动锁 (level 13) 内取内核堆锁 (level 2).
fn reap_free() {
    let mut removed: [Option<Vt>; VT_SLOTS] = core::array::from_fn(|_| None);
    let mut reaped: [u8; VT_SLOTS] = [0; VT_SLOTS];
    let mut reaped_n = 0usize;
    {
        let Some(mut table) = super::GFX_CONSOLE.try_lock() else {
            return;
        };
        let active = table.active as usize;
        for idx in 2..=MAX_VTS as usize {
            if idx == active {
                continue;
            }
            if VT_USERS[idx].load(Ordering::Acquire) == 0
                && VT_EVER_OPENED[idx].load(Ordering::Acquire)
                && table.slots[idx].is_some()
            {
                removed[idx] = table.slots[idx].take();
                if let Ok(vt) = u8::try_from(idx) {
                    reaped[reaped_n] = vt;
                    reaped_n += 1;
                }
            }
        }
    }
    // 输入环与前台组在 VT 表锁外清: 避免 GFX_CONSOLE → VT_INPUT 的嵌套锁序.
    for &vt in &reaped[..reaped_n] {
        clear_input(vt);
        VT_FG_PGRP[vt as usize].store(0, Ordering::Release);
        VT_CT_SESSION[vt as usize].store(0, Ordering::Release);
    }
    // removed 在锁外析构: GfxConsole 的 Vec 释放会取内核堆锁.
    drop(removed);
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
    // Bochs KMS 仍停在上一个 GUI 的 32bpp 模式时, 先恢复启动阶段保存的
    // DISPI 模式再让文本控制台重绘, 否则控制台几何/像素格式与扫描输出不符.
    if crate::privileged::driver::display::bochs::is_active()
        && !crate::privileged::driver::display::bochs::restore_boot_mode()
    {
        return false;
    }
    {
        let Some((old_console, new_console)) = table.pair_mut(old, target) else {
            return false;
        };
        // VT 切换撤销 GUI 显示权: 旧 GUI 的 DRM master 随 cookie 清空自动失效,
        // 切回原 VT 后用户态必须重新 SET_MASTER 并重新提交一帧.
        super::revoke_gui_owner_locked();
        old_console.suspend();
        new_console.resume(fb);
    }
    table.active = target;
    ACTIVE_VT.store(target, Ordering::Release);
    true
}

/// 循环切换目标: 1..=16 首尾相接, 供 Alt+Left/Right 使用.
fn cycle_target(delta: i8) -> u8 {
    let current = match active() {
        0 => 1,
        vt => vt,
    };
    if delta < 0 {
        if current <= 1 { MAX_VTS } else { current - 1 }
    } else if current >= MAX_VTS {
        1
    } else {
        current + 1
    }
}

/// softirq 入口: 取走 IRQ 侧写入的目标号并执行切换.
fn console_softirq() {
    let Some(request) = crate::privileged::driver::input::take_pending_vt() else {
        return;
    };
    let target = match request {
        crate::privileged::driver::input::VT_CYCLE_PREV => cycle_target(-1),
        crate::privileged::driver::input::VT_CYCLE_NEXT => cycle_target(1),
        vt => vt,
    };
    if switch(target) {
        crate::klog_info!(Driver, "[VT] switch: active={}", target);
    } else {
        crate::klog_warn!(Driver, "[VT] switch failed: target={}", target);
    }
}
