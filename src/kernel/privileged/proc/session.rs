#![deny(unsafe_code)]
#![deny(missing_docs)]
//! @SAFE: 本文件不含 unsafe 代码。所有 unsafe 操作已委托至 privileged API。
//! 会话 / 进程组 / 控制终端 — privileged 机制实现
//!
//! ## DECISION-J 归属反转记录 (2026-09-13)
//!
//! 策略代码 (会话管理 + 进程组 + 控制终端规则) 于 T1-6 (2026-06-16) 迁至
//! `functions::proc::session`, 本文件仅 re-export。按统一判据反转：
//! 会话/进程组是进程关系机制状态, `sys_tcgetpgrp/sys_tcsetpgrp` 被 privileged
//! syscall dispatch 直接消费 + proc 顶层导出 — 属机制项, 迁回。依赖闭包
//! 仅 privileged。
//!
//! functions 侧改 `pub use crate::privileged::proc::session::*`
//! 保持 API 兼容 (functions→privileged 合法方向)。
//! 日志使用 `privileged::klog::serial_write_bytes` (safe API).
//! 进程表访问使用 privileged 的安全 API (`PROCESS_TABLE`, `process_get_current_pid`).
//!
//! ## POSIX 语义
//!
//! - **会话 (session)**: 一组进程组的集合, 由 `setsid()` 创建, SID = 创建者 PID
//! - **进程组 (process group)**: 一组进程的集合, 用于信号广播
//! - **控制终端 (controlling terminal)**: 每个会话最多一个, 前台进程组接收终端信号

use crate::privileged::config::MAX_SESSIONS;
use crate::privileged::klog::serial_write_bytes;
use crate::privileged::proc::PROCESS_TABLE;
use crate::privileged::proc::Process;
use crate::privileged::proc::process_get_current_pid;
use crate::privileged::sync::IrqSpinLock as Mutex;
use core::sync::atomic::Ordering;

fn log(s: &str) {
    serial_write_bytes(s.as_bytes());
}

fn log_num(n: u64) {
    if n == 0 {
        log("0");
        return;
    }
    let mut buf = [0u8; 20];
    let mut num = n;
    let mut i = 19;
    while num > 0 {
        buf[i] = (num % 10) as u8 + b'0';
        num /= 10;
        i -= 1;
    }
    let s = core::str::from_utf8(&buf[i + 1..]).unwrap_or("?");
    log(s);
}

// ============================================================================
// Session 数据结构
// ============================================================================

/// 会话状态 — `Active` 表示会话有效, `Zombie` 表示会话待回收或槽位空闲。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum SessionState {
    /// 会话有效, 可被查找与分配
    Active = 0,
    /// 会话待回收或槽位空闲
    Zombie = 1,
}

/// 会话结构体
///
/// 字段名对应 C `session_id`（本结构体原字段名）.
#[repr(C)]
pub struct Session {
    /// 会话 ID (SID; 0 表示槽位空闲)
    pub sid: core::sync::atomic::AtomicU64,
    /// 创建者 PWM (进程权重管理) 标识
    pub pwm: core::sync::atomic::AtomicU64,
    /// 父会话 SID (0 = 无父会话)
    pub parent_sid: core::sync::atomic::AtomicU64,
    /// 控制终端 (本内核存 **VT 编号**, 不是 Linux 的 `dev_t`; 0 = 无)
    pub terminal: core::sync::atomic::AtomicU64,
    /// 前台进程组 ID
    pub foreground_pgid: core::sync::atomic::AtomicU32,
    /// 会话创建时刻
    pub create_time: core::sync::atomic::AtomicU64,
    /// 会话状态 (`SessionState` 的 u32 编码)
    pub state: core::sync::atomic::AtomicU32,
    /// 会话内进程链表头 (进程 ID 链)
    pub process_list: core::sync::atomic::AtomicU64,
    /// 会话内进程数量
    pub process_count: core::sync::atomic::AtomicU32,
    /// 会话表内下一个槽位索引 (0 = 无)
    pub next: core::sync::atomic::AtomicU64,
}

impl Default for Session {
    fn default() -> Self {
        Self::new()
    }
}

impl Session {
    /// 构造全零初始化的会话槽位 (状态为 `Zombie`)
    #[must_use]
    pub const fn new() -> Self {
        Self {
            sid: core::sync::atomic::AtomicU64::new(0),
            pwm: core::sync::atomic::AtomicU64::new(0),
            parent_sid: core::sync::atomic::AtomicU64::new(0),
            terminal: core::sync::atomic::AtomicU64::new(0),
            foreground_pgid: core::sync::atomic::AtomicU32::new(0),
            create_time: core::sync::atomic::AtomicU64::new(0),
            state: core::sync::atomic::AtomicU32::new(SessionState::Zombie as u32),
            process_list: core::sync::atomic::AtomicU64::new(0),
            process_count: core::sync::atomic::AtomicU32::new(0),
            next: core::sync::atomic::AtomicU64::new(0),
        }
    }
}

// ============================================================================
// SessionManager
// ============================================================================

/// 会话管理器 — 以固定容量数组维护会话表, 并自增分配会话 ID。
pub struct SessionManager {
    session_table: Mutex<[Session; MAX_SESSIONS]>,
    next_session_id: core::sync::atomic::AtomicU64,
}

impl Default for SessionManager {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionManager {
    /// 构造会话管理器 (会话表置空, 会话 ID 从 1 起分配)
    #[must_use]
    pub const fn new() -> Self {
        Self {
            session_table: Mutex::new([const { Session::new() }; MAX_SESSIONS]),
            next_session_id: core::sync::atomic::AtomicU64::new(1),
        }
    }

    /// 初始化会话管理器 (输出初始化日志)
    pub fn init() {
        log("Session manager initialized\n");
    }

    fn alloc_session(&self) -> Option<usize> {
        let table = self.session_table.lock();
        (0..MAX_SESSIONS).find(|&i| table[i].sid.load(Ordering::SeqCst) == 0)
    }

    /// 创建新会话, 返回 `session_id`
    pub fn create(&self, pwm: u64) -> Option<u64> {
        let idx = self.alloc_session()?;
        let sid = self.next_session_id.fetch_add(1, Ordering::SeqCst);

        let mut table = self.session_table.lock();
        let session = &mut table[idx];

        session.sid.store(sid, Ordering::SeqCst);
        session.pwm.store(pwm, Ordering::SeqCst);
        session.parent_sid.store(0, Ordering::SeqCst);
        session.terminal.store(0, Ordering::SeqCst);
        session.foreground_pgid.store(0, Ordering::SeqCst);
        session.create_time.store(0, Ordering::SeqCst);
        session
            .state
            .store(SessionState::Active as u32, Ordering::SeqCst);
        session.process_list.store(0, Ordering::SeqCst);
        session.process_count.store(0, Ordering::SeqCst);
        session.next.store(0, Ordering::SeqCst);

        log("Session created: SID=");
        log_num(sid);
        log("\n");

        Some(sid)
    }

    /// 创建会话, SID = `leader_pid` (setsid 语义)
    pub fn create_with_sid(&self, leader_pid: u32, pwm: u64) -> Option<u64> {
        let idx = self.alloc_session()?;
        let sid = u64::from(leader_pid);

        let mut table = self.session_table.lock();
        let session = &mut table[idx];

        session.sid.store(sid, Ordering::SeqCst);
        session.pwm.store(pwm, Ordering::SeqCst);
        session.parent_sid.store(0, Ordering::SeqCst);
        session.terminal.store(0, Ordering::SeqCst);
        session.foreground_pgid.store(leader_pid, Ordering::SeqCst);
        session.create_time.store(0, Ordering::SeqCst);
        session
            .state
            .store(SessionState::Active as u32, Ordering::SeqCst);
        session.process_list.store(0, Ordering::SeqCst);
        session.process_count.store(0, Ordering::SeqCst);
        session.next.store(0, Ordering::SeqCst);

        Some(sid)
    }

    /// 销毁会话: 清空 SID 与终端关联, 状态置 `Zombie`, 槽位可复用
    pub fn destroy(&self, session_id: u64) {
        if let Some(idx) = self.find_session(session_id) {
            let mut table = self.session_table.lock();
            let session = &mut table[idx];

            session.sid.store(0, Ordering::SeqCst);
            session
                .state
                .store(SessionState::Zombie as u32, Ordering::SeqCst);
            session.process_list.store(0, Ordering::SeqCst);
            session.process_count.store(0, Ordering::SeqCst);
            session.terminal.store(0, Ordering::SeqCst);
            session.foreground_pgid.store(0, Ordering::SeqCst);

            log("Session destroyed: SID=");
            log_num(session_id);
            log("\n");
        }
    }

    fn find_session(&self, session_id: u64) -> Option<usize> {
        let table = self.session_table.lock();
        (0..MAX_SESSIONS).find(|&i| table[i].sid.load(Ordering::SeqCst) == session_id)
    }

    /// 按 SID 查找会话槽位索引
    pub fn get_session(&self, session_id: u64) -> Option<usize> {
        self.find_session(session_id)
    }

    /// 绑定会话的控制终端; 已绑定**同一个**终端视为成功 (幂等).
    ///
    /// `dev` 在本内核是 **VT 编号** (不是 Linux 的 `dev_t` —— tty 层没有设备号);
    /// 已绑定到另一个终端时返回 `false`, 不做抢占 —— 抢占需要 capability 模型,
    /// 见 [`bind_controlling_terminal`] 的说明.
    pub fn set_controlling_terminal(&self, session_id: u64, dev: u64) -> bool {
        if let Some(idx) = self.find_session(session_id) {
            let table = self.session_table.lock();
            let session = &table[idx];
            let current = session.terminal.load(Ordering::SeqCst);
            if current == 0 {
                session.terminal.store(dev, Ordering::SeqCst);
                return true;
            }
            return current == dev;
        }
        false
    }

    /// 获取会话的控制终端
    pub fn get_controlling_terminal(&self, session_id: u64) -> u64 {
        self.find_session(session_id).map_or(0, |idx| {
            let table = self.session_table.lock();
            table[idx].terminal.load(Ordering::SeqCst)
        })
    }

    /// 释放会话的控制终端 (终端侧与会话侧一起清)
    pub fn release_controlling_terminal(&self, session_id: u64) {
        if let Some(idx) = self.find_session(session_id) {
            let table = self.session_table.lock();
            let vt = table[idx].terminal.load(Ordering::SeqCst);
            table[idx].terminal.store(0, Ordering::SeqCst);
            table[idx].foreground_pgid.store(0, Ordering::SeqCst);
            drop(table);
            // 终端侧的归属也要还回去, 否则该 VT 会被已消失的会话永久占住.
            if let Ok(vt) = u8::try_from(vt) {
                crate::privileged::console::vt_release_ct_session(vt, session_id);
            }
        }
    }

    /// 设置前台进程组.
    ///
    /// 当前（C2a 起）**无写入方**：前台组已改挂到终端（`console/vt.rs::VT_FG_PGRP`），
    /// 会话级字段只被读、被 `release_controlling_terminal` 清零。`session_leader_exit`
    /// 也不再读它（已改读控制终端的前台组并按 Linux 语义投递 SIGHUP/SIGCONT），
    /// 故 `get_foreground_pgid()` / `signal_foreground_pgid()` 仍是空转的，不要拿它们
    /// 当投递目标。已登记 R1 零引用台账。
    pub fn set_foreground_pgid(&self, session_id: u64, pgid: u32) -> bool {
        if let Some(idx) = self.find_session(session_id) {
            let table = self.session_table.lock();
            table[idx].foreground_pgid.store(pgid, Ordering::SeqCst);
            return true;
        }
        false
    }

    /// 获取前台进程组
    pub fn get_foreground_pgid(&self, session_id: u64) -> u32 {
        self.find_session(session_id).map_or(0, |idx| {
            let table = self.session_table.lock();
            table[idx].foreground_pgid.load(Ordering::SeqCst)
        })
    }
}

/// 全局会话管理器实例
pub static SESSION_MANAGER: SessionManager = SessionManager::new();

/// 会话子系统初始化入口 — 初始化全局 [`SESSION_MANAGER`]。
pub fn init() {
    SessionManager::init();
}

// ============================================================================
// 系统调用策略
// ============================================================================

/// setsid — 创建新会话
///
/// K-04: 会话与进程组是线程组属性; 组内任一线程调用作用于整个线程组,
/// SID 取线程组 tgid (`getpid` 语义).
pub fn proc_setsid() -> i64 {
    let pid = process_get_current_pid();
    if pid == 0 {
        return -1;
    }

    let Some((tgid, effective_pgid)) =
        PROCESS_TABLE.with_process(pid, |p| (p.tgid(), p.group().pgid()))
    else {
        return -1;
    };

    // POSIX: 进程组组长不得调用 setsid
    if effective_pgid == tgid {
        return -1;
    }

    SESSION_MANAGER.create_with_sid(tgid, 0).map_or(-1, |sid| {
        PROCESS_TABLE.with_process(pid, |p| {
            p.group().set_session_id(sid);
            p.group().set_pgid(tgid);
        });
        sid.cast_signed()
    })
}

/// getsid(pid) — 取会话 ID
pub fn proc_getsid(pid: i32) -> i64 {
    if pid < 0 {
        return -22;
    }

    let target_pid = if pid == 0 {
        process_get_current_pid()
    } else {
        pid.cast_unsigned()
    };

    if target_pid == 0 {
        return -3;
    }

    PROCESS_TABLE
        .with_process(target_pid, |p| {
            let sid = p.group().session_id();
            if sid == 0 {
                i64::from(p.tgid())
            } else {
                sid.cast_signed()
            }
        })
        .unwrap_or(-3)
}

/// setpgid(pid, pgid) — 设置进程组
///
/// K-04: `pid` 定位线程组, 整个组迁移到 `new_pgid`; 线程不会与所属组分裂.
pub fn proc_setpgid(pid: i32, pgid_arg: i32) -> i64 {
    if pid < 0 || pgid_arg < 0 {
        return -22;
    }

    let current_pid = process_get_current_pid();
    if current_pid == 0 {
        return -3;
    }
    let target_pid = if pid == 0 {
        current_pid
    } else {
        pid.cast_unsigned()
    };

    let current_tgid = PROCESS_TABLE
        .with_process(current_pid, Process::tgid)
        .unwrap_or(current_pid);
    let sid_current = PROCESS_TABLE
        .with_process(current_pid, |p| p.group().session_id())
        .unwrap_or(0);

    // 阶段 1: 单次加锁校验 target 的会话与组间关系.
    let Some((sid_target, target_tgid, is_self, is_child)) =
        PROCESS_TABLE.with_process(target_pid, |p| {
            (
                p.group().session_id(),
                p.tgid(),
                p.tgid() == current_tgid,
                p.group().parent() == current_tgid,
            )
        })
    else {
        return -3;
    };

    if sid_current != sid_target {
        return -1;
    }
    if !is_self && !is_child {
        return -1;
    }

    let new_pgid = if pgid_arg == 0 {
        target_tgid
    } else {
        pgid_arg.cast_unsigned()
    };

    // 阶段 2: 校验目标进程组归属 (独立加锁; 不得在 `processes` 锁内嵌套
    // `with_process` / `for_each`, 否则不可重入锁同核自死锁).
    if new_pgid != target_tgid {
        let group_in_session = PROCESS_TABLE
            .with_process(new_pgid, |leader| {
                leader.tgid() == new_pgid && leader.group().session_id() == sid_current
            })
            .unwrap_or(false);

        if !group_in_session {
            let mut found = false;
            PROCESS_TABLE.for_each(|proc| {
                if proc.group().pgid() == new_pgid && proc.group().session_id() == sid_current {
                    found = true;
                }
                true
            });
            if !found {
                return -22;
            }
        }
    }

    // 阶段 3: 写入线程组的新 pgid.
    match PROCESS_TABLE.with_process(target_pid, |p| {
        p.group().set_pgid(new_pgid);
    }) {
        Some(()) => 0,
        None => -3,
    }
}

/// 当前线程组的进程组 ID; 无当前进程时返回 0.
///
/// 与 [`proc_getpgid`] 的区别: 本函数只回答"我是哪个组的", 不做 pid 解析,
/// 供 tty 作业控制 (前台组比对 / 打开时认领) 在热路径上直接调用.
#[must_use]
pub fn current_pgid() -> u32 {
    let pid = process_get_current_pid();
    if pid == 0 {
        return 0;
    }
    PROCESS_TABLE
        .with_process(pid, |proc| proc.group().pgid())
        .unwrap_or(0)
}

/// getpgid(pid) — 取进程组 ID
pub fn proc_getpgid(pid: i32) -> i64 {
    if pid < 0 {
        return -22;
    }
    let target_pid = if pid == 0 {
        process_get_current_pid()
    } else {
        pid.cast_unsigned()
    };
    if target_pid == 0 {
        return -3;
    }
    PROCESS_TABLE
        .with_process(target_pid, |proc| i64::from(proc.group().pgid()))
        .unwrap_or(-3)
}

// ============================================================================
// 控制终端辅助
// ============================================================================

/// 当前线程组所属会话的 SID; 尚未加入会话 (引导期) 返回 0.
#[must_use]
pub fn current_session_id() -> u64 {
    let pid = process_get_current_pid();
    if pid == 0 {
        return 0;
    }
    PROCESS_TABLE
        .with_process(pid, |p| p.group().session_id())
        .unwrap_or(0)
}

/// TIOCSCTTY 的机制面 — 把当前会话的控制终端绑定为 VT `vt`.
///
/// 前置 (Linux `tiocsctty` 同款): 调用者的线程组必须就是会话 leader
/// (`sid != 0 && sid == tgid`); 会话尚无控制终端, 或已绑定到同一个 VT.
///
/// `force` 对应 `TIOCSCTTY` 的 `arg == 1`: Linux 用它允许持有 `CAP_SYS_ADMIN`
/// 的会话 leader 抢占已有控制终端. 本内核没有 capability 模型, 因此**不实现
/// 抢占** —— `force == true` 与普通调用同样失败, 不假装成功.
///
/// 返回 `0` 成功; `-1`(`EPERM`: 非会话 leader / 已被别的终端占用);
/// `-6`(`ENXIO`: VT 编号越界).
pub fn bind_controlling_terminal(vt: u8, force: bool) -> i64 {
    let pid = process_get_current_pid();
    if pid == 0 {
        return -1;
    }
    let Some((tgid, sid)) = PROCESS_TABLE.with_process(pid, |p| (p.tgid(), p.group().session_id()))
    else {
        return -1;
    };
    // force 只影响"已有控制终端时是否抢占"; 本内核一律不抢占, 故只标注意图.
    let _ = force;
    if sid == 0 || sid != u64::from(tgid) {
        return -1;
    }
    if vt == 0 || vt > crate::privileged::console::vt_capacity() {
        return -6;
    }
    // 幂等: 本会话已绑定同一终端 (Linux `tiocsctty` 对同一会话返回 0).
    if SESSION_MANAGER.get_controlling_terminal(sid) == u64::from(vt) {
        return 0;
    }
    // 终端侧先认领: 已被**别的**会话占用时返回 `EPERM` —— 只记会话侧会让第二个
    // 会话把同一块屏也认成自己的控制终端, "不抢占"就不成立了.
    if !crate::privileged::console::vt_claim_ct_session(vt, sid) {
        return -1;
    }
    if SESSION_MANAGER.set_controlling_terminal(sid, u64::from(vt)) {
        0
    } else {
        // 会话侧已有另一个终端 (或槽位消失): 回滚终端侧认领, 不留半绑定.
        crate::privileged::console::vt_release_ct_session(vt, sid);
        -1
    }
}

/// 当前进程所在会话的控制终端 VT 编号; 无会话 / 尚未绑定 / 槽位编号越界返回 `None`.
///
/// `/dev/tty` 的 open 用它决定绑定哪块屏: 只有控制终端这一条路. 返回 `None`
/// 时调用方按 Linux `tty_open` 报 `ENXIO` —— C2b2 的"回退 active"已在 C4 撤销
/// (`docs/plan/console-tty-linux-semantics.md`).
#[must_use]
pub fn current_controlling_vt() -> Option<u8> {
    let sid = current_session_id();
    if sid == 0 {
        return None;
    }
    let vt = SESSION_MANAGER.get_controlling_terminal(sid);
    u8::try_from(vt).ok().filter(|v| *v != 0)
}

/// 获取当前会话的前台进程组
pub fn get_foreground_pgid() -> u32 {
    let pid = process_get_current_pid();
    if pid == 0 {
        return 0;
    }
    let sid = PROCESS_TABLE
        .with_process(pid, |p| p.group().session_id())
        .unwrap_or(0);
    if sid == 0 {
        return 0;
    }
    SESSION_MANAGER.get_foreground_pgid(sid)
}

// tcsetpgrp / tcgetpgrp syscall 策略已迁至 functions
// (`functions::proc::session::tcsetpgrp_syscall` / `tcgetpgrp_syscall`, T2 批 2,
// syscall-followup) — 本文件仅保留机制 (`SessionManager` / 会话进程组查询辅助).

/// 向前台进程组发送信号
///
/// **空转**：读的是会话级 `foreground_pgid`，自 C2a 起无写入方（恒 0）。真正的
/// 前台组在终端侧；会话 leader 退出的挂断路径已直接读 `VT_FG_PGRP`，不经此函数。
pub fn signal_foreground_pgid(sig: u8) {
    let pgid = get_foreground_pgid();
    if pgid == 0 {
        return;
    }
    crate::privileged::proc::do_signal_send_extended(-pgid.cast_signed(), sig).ok();
}

/// 会话 leader 退出时脱挂控制终端
///
/// K-04: 仅在线程组最后一个成员退出时调用; 会话归属按组 tgid 判定.
///
/// 对齐 Linux `disassociate_ctty(on_exit=1)` 的三步:
/// 1. 向**控制终端的前台进程组**投递 `SIGHUP`, 再投递 `SIGCONT` ——
///    顺序不能反: 被停止的组要先恢复才会去处理挂断;
/// 2. 把终端的前台组置空 (Linux `tty->ctrl.pgrp = NULL`);
/// 3. 释放控制终端归属.
///
/// 前台组的真实来源是终端 (`console/vt.rs::VT_FG_PGRP`), 不是会话级的
/// `SessionManager::foreground_pgid` —— 后者自 C2a 起无写入方, 恒为 0, 拿它
/// 当投递目标等于永远不发信号 (本函数此前的形态).
pub fn session_leader_exit(pid: u32) {
    let Some((tgid, sid)) = PROCESS_TABLE.with_process(pid, |p| (p.tgid(), p.group().session_id()))
    else {
        return;
    };

    if sid == 0 || sid != u64::from(tgid) {
        return;
    }

    // 控制终端 → 该 VT 的前台组; 无控制终端 / 槽位已回收时无可投递目标.
    let ct_vt = u8::try_from(SESSION_MANAGER.get_controlling_terminal(sid))
        .ok()
        .filter(|vt| *vt != 0);

    let fg_pgid = ct_vt
        .and_then(crate::privileged::console::vt_fg_pgrp)
        .unwrap_or(0);

    if fg_pgid != 0 {
        const SIGHUP: u8 = 1;
        const SIGCONT: u8 = 18;
        crate::privileged::proc::do_signal_send_extended(-fg_pgid.cast_signed(), SIGHUP).ok();
        crate::privileged::proc::do_signal_send_extended(-fg_pgid.cast_signed(), SIGCONT).ok();
    }

    if let Some(vt) = ct_vt {
        crate::privileged::console::vt_clear_fg_pgrp(vt);
    }

    SESSION_MANAGER.release_controlling_terminal(sid);
}
