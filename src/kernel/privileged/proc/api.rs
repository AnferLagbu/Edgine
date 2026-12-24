//! 进程管理子系统 API 层
//!
//! 为内核其它模块提供进程/线程/调度的统一入口。
//!
//! ## 模块结构
//! - `proc_ops` — 进程创建/销毁/查询/操作 (`CProcess` + process_* 函数)
//! - `sched_ops` — 调度器操作 (scheduler_* 函数)
//! - `raw` — 裸指针/FFI 桥接
//!
//! 等待队列不在本层: 队列本体在 `privileged::ipc::types::WaitQueue`, 入队/唤醒
//! 的调度侧衔接在 `functions::ipc` (曾经存在的 `wait_queue_*` 空桩 FFI 门面
//! 已按 §5 F9 删除).
//!
//! ## 调用方契约
//! - `syscall::mod` — fork/execve/exit/wait4/kill/getpid 等系统调用
//! - `syscall::mmap` — mmap 通过 `process_get_current_pid` 获取当前进程
//! - `ipc::pipe/shm/signal` — IPC 操作需关联当前进程 PID 和 PWM
//! - `freg::recovery` — 进程域纳入FREG恢复
//! - `sgeg::session` — 会话管理器注册/注销进程
//! - `fs::procfs` — `/proc` 文件系统读取进程列表
//!
//! ## 安全约束
//! - `CURRENT_PROCESS_PTR` 用 `AtomicU64` 无锁读写,但 `C_CURRENT_PROCESS` 是 unsafe static mut
//! - 不存在进程懒初始化：上述两个当前进程状态只由上下文切换路径经
//!   `update_current_process_ptr()` 写入，init 进程 (pid=1) 由启动编排
//!   `functions::init::launch_first_user_process` 显式创建
//! - `process_exit()` 必须在内核态调用,退出前切换到内核 CR3
//! - `PROCESS_TABLE` / `SCHEDULER` 均为全局单例,内部有锁保护
//!
//! ## 性能特征
//! - 进程查找: O(1) 哈希表
//! - 进程创建: O(N) PID 扫描 (N ≤ 65536)
//! - 上下文切换: asm stub, ~200 CPU cycles

#![deny(missing_docs)]

use core::sync::atomic::Ordering;

use super::proc_ops;
use super::sched_ops;
use super::user_proc::USER_PROC_MANAGER;

// 向后兼容 re-export: 将已拆分至 proc_ops / sched_ops 的函数重新导出
// 使外部代码仍可通过 `proc::api::*` 路径访问
pub use proc_ops::*;
pub use sched_ops::*;

// ============================================================================
// 会话/用户进程初始化
// ============================================================================

// SAFETY: FFI 导出函数，通过 C ABI 与外部代码互操作
/// 初始化会话管理器。
#[unsafe(no_mangle)]
pub extern "C" fn session_init() {
    super::session::SessionManager::init();
}

// SAFETY: FFI 导出函数，通过 C ABI 与外部代码互操作
/// 初始化用户进程管理器。
#[unsafe(no_mangle)]
pub extern "C" fn user_proc_init() {
    super::user_proc::UserProcManager::init();
}

// ============================================================================
// init 启动状态查询 (供 functions 包装)
// ============================================================================

/// init 启动状态: 0=未启动, 1=initramfs 解压中, 2=init ELF 加载中, 3=已 Ring 3 进入
static INIT_STATUS: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

/// 获取 init 启动状态
pub fn init_launch_status() -> u32 {
    INIT_STATUS.load(core::sync::atomic::Ordering::Acquire)
}

/// 由 functions 层启动编排 (`launch_first_user_process`) 设置 init 启动状态
pub fn set_init_status(s: u32) {
    INIT_STATUS.store(s, core::sync::atomic::Ordering::Release);
}

// ============================================================================
// PID 位图槽位回收 (供 functions 包装)
// ============================================================================

/// 归还由 `proc_alloc_pid` 分配、但尚未登记进进程表的 PID 位图槽位.
///
/// PCB 未入表时 `Process::drop` 不碰位图 (只有 `remove_and_free` 才释放), 故
/// fork/clone 的登记前失败路径必须显式归还, 否则该 PID 永久占用. 已入表的进程
/// 一律走删除/收割路径, 不得调用本函数.
pub fn proc_free_pid(pid: u32) {
    super::PROCESS_TABLE.free_pid(pid);
}

/// 当前进程表占用的 PID 槽位数 (供 functions 层做 `RLIMIT_NPROC` 检查).
///
/// 只读快照；不返回进程对象，也不暴露进程表全局。
pub fn proc_used_count() -> usize {
    super::PROCESS_TABLE.used_count()
}

// ============================================================================
// 用户进程加载与进入
// ============================================================================

// SAFETY: FFI 导出函数，通过 C ABI 与外部代码互操作
/// 从内存中的 ELF 镜像加载用户进程。
#[unsafe(no_mangle)]
pub extern "C" fn user_proc_load_elf_from_memory(
    elf_data: *const u8,
    elf_size: u64,
    pwm: u64,
) -> i32 {
    USER_PROC_MANAGER.load_elf_from_memory(elf_data as usize, elf_size, pwm)
}

// SAFETY: FFI 导出函数，通过 C ABI 与外部代码互操作
/// 从内存中的主 ELF + 可选解释器加载用户进程（D2 双映像入口）。
///
/// `interp_data == null && interp_size == 0` 等价于静态单映像；两个参数只给
/// 一个时由 loader 拒绝。解释器缓冲由 functions 层读入，调用期间必须有效。
#[unsafe(no_mangle)]
pub extern "C" fn user_proc_load_elf_from_memory_with_interp(
    elf_data: *const u8,
    elf_size: u64,
    interp_data: *const u8,
    interp_size: u64,
    pwm: u64,
) -> i32 {
    USER_PROC_MANAGER.load_elf_from_memory_with_interp(
        elf_data as usize,
        elf_size,
        interp_data as usize,
        interp_size,
        pwm,
    )
}

/// 在 ELF 加载完成后, 在用户栈上建立 argv/envp (供 exec 系统调用使用)
// SAFETY: FFI 导出函数，通过 C ABI 与外部代码互操作
#[unsafe(no_mangle)]
///
/// # Safety
///
/// `name` 是合法的 C 字符串 (以 NUL 结尾). 进程表已初始化.
pub unsafe extern "C" fn user_proc_setup_argv(
    pid: u32,
    argv: *const *const u8,
    arg_count: u32,
    envp: *const *const u8,
    env_count: u32,
) -> i32 {
    // SAFETY: `USER_PROC_MANAGER.get` 的句柄在进程表锁内有效 (INV-USER-PROC-2);
    // argv/envp 由本 fn 的 `# Safety` 段约束为有效指针数组.
    unsafe {
        let Some(proc) = USER_PROC_MANAGER.get(pid) else {
            return -1;
        };

        let sp = super::user_proc::UserProcManager::setup_user_stack(
            proc,
            argv,
            arg_count as usize,
            envp,
            env_count as usize,
        );

        if sp == 0 { -1 } else { 0 }
    }
}

/// 为没有 argv/envp 的 PID 1 建立带 auxv 的初始栈 (安全包装)。
///
/// functions 层禁止 `unsafe`；空参数指针与计数由本函数内部固定，调用方只传 pid.
#[must_use]
pub fn user_proc_setup_empty_argv(pid: u32) -> i32 {
    // SAFETY: argv/envp 为空指针且计数为 0，setup_user_stack 只按空数组处理.
    unsafe { user_proc_setup_argv(pid, core::ptr::null(), 0, core::ptr::null(), 0) }
}

/// 设置进程 `comm`（`/proc/<pid>/status` 的 `Name`）。
///
/// 调用方负责按 Linux `TASK_COMM_LEN` 折叠（见
/// `functions::proc::comm`）；本函数只做进程表写入，不做截断或校验。
///
/// 返回 0 表示已写入；进程不存在返回 -1。
#[must_use]
pub fn user_proc_set_name(pid: u32, name: &str) -> i32 {
    proc_ops::process_with(pid, |proc| {
        *proc.name.lock() = alloc::string::String::from(name);
    })
    .map_or(-1, |()| 0)
}

// SAFETY: FFI 导出函数，通过 C ABI 与外部代码互操作
/// 按 PID 进入指定用户进程 (Ring 3 / EL0)。
#[unsafe(no_mangle)]
pub extern "C" fn user_proc_enter_by_pid(pid: u32) -> i32 {
    crate::klog_boot_info!("[USER] user_proc_enter_by_pid: pid={}", pid);

    let (pid_val, pwm_val, state_val) = USER_PROC_MANAGER
        .with_process(pid, |proc| {
            (
                u64::from(proc.process().pid.0),
                proc.process().pwm.load(Ordering::SeqCst),
                proc.process().state.load(Ordering::SeqCst),
            )
        })
        .unwrap_or((0, 0, 0));

    crate::klog_boot_info!(
        "[USER] with_process result: pid_val={:#X} pwm_val={:#X} state_val={}",
        pid_val,
        pwm_val,
        state_val
    );

    if pid_val == 0 {
        crate::klog_boot_info!("[USER] pid_val is 0, returning -1");
        return -1;
    }

    proc_ops::C_CURRENT_PROCESS.map_mut(|p| {
        p.pid = pid_val;
        p.pwm = pwm_val;
        p.state = state_val;
        p.parent_pid = 1;
    });

    super::scheduler::Scheduler::set_current(pid);

    crate::klog_boot_info!("[USER] calling USER_PROC_MANAGER.get({})", pid);
    USER_PROC_MANAGER.get(pid).map_or(-1, |proc| {
        // 诊断：打印从 Process 读取的 kernel_stack 值
        // SAFETY: `USER_PROC_MANAGER.get` 的句柄在进程表锁内有效 (INV-USER-PROC-2);
        // 本处只读其 `kernel_stack` 原子字段.
        let p_kstack = unsafe {
            (*proc)
                .process()
                .kernel_stack
                .load(core::sync::atomic::Ordering::SeqCst)
        };
        crate::klog_boot_info!(
            "[USER] got proc={:#X}, Process.kstack={:#X}",
            proc as u64,
            p_kstack
        );
        crate::klog_boot_info!("[USER] calling enter()");
        // SAFETY: proc 来自 USER_PROC_MANAGER.get(pid), 分配生命周期由管理器持有.
        unsafe {
            USER_PROC_MANAGER.enter(proc);
        }
        0
    })
}

/// 进入指定用户进程 (Ring 3 / EL0): 设置当前进程槽位 → 切换用户态.
///
/// L-02 机制入口: functions 层启动编排 (`functions::init::launch_first_user_process`)
/// 经此完成进入用户态的最后两步, 无需访问 privileged 内部 `C_CURRENT_PROCESS`.
///
/// 正常路径下 `USER_PROC_MANAGER.enter` 切走不返回; 若返回, 由调用方决定后续.
pub fn enter_user_process(pid: u32) {
    proc_ops::C_CURRENT_PROCESS.map_mut(|p| {
        p.pid = u64::from(pid);
        p.pwm = 0;
        p.state = 2;
        p.parent_pid = 1;
    });

    // 关键: **不得**在此将首进程 `SCHEDULER.add` 入队. 该进程随即经
    // `user_proc_enter_by_pid` 的 iretq 直入用户态并物理运行; 若同时留在 EEVDF 树中,
    // 即成为"已运行 + 仍在 rq"的幽灵条目 —— 其它核的 `load_balance` 会偷走该条目
    // 并二次派发, 导致同一进程的唯一内核栈被两核并发使用 (栈互踩 ⇒ 野跳崩溃).
    // 首进程的运行由 `schedule()` 的 `keep_current` 兜底保住, 待其首次被抢占时再经
    // `prev_requeue` 正常入树, 语义闭合.
    //
    // 仍需先把 ProcessContext 填成有效用户态上下文 (cr3/rip/rsp), 维持
    // "可运行 ⇒ 上下文有效" 不变式, 使此后任意抢占路径均能正确进入用户态.
    //
    // P-21 投送屏障也必须在此补置: 首进程不经 `schedule()` 上核, `schedule()` 的
    // 唯一置位点 (`next_snap`) 看不见它; 若 `on_cpu == false` 且
    // `rq_cpu == NO_RQ_CPU`, 则 `place_barrier` / `place_locked` 的
    // `src.is_running` 判据 / `on_current` 源核核查对它**同时盲视** ——
    // block→switch 窗口内的子进程退出唤醒可把它投到另一核, 两核交叠同一块
    // 内核栈 (P-78 实测: 次核 #UD 落在 lockdep 调用中, 主核随即停摆于
    // `LOG_EMIT_LOCK`). 清位仍只归 `reap_off_cpu`: 首次被抢占后, 由其 prev 收尾
    // 所在核的下一轮 `schedule()` 入口清位并补投.
    if let Some(proc) = USER_PROC_MANAGER.get(pid) {
        // SAFETY: proc 来自 USER_PROC_MANAGER.get(pid) 且尚未卸载, 分配生命周期有效.
        unsafe {
            super::user_proc::UserProcManager::init_first_entry_context(proc);
            let proc_ref = &*proc;
            proc_ref
                .process()
                .eevdf_on_cpu
                .store(true, Ordering::Release);
            proc_ref
                .process()
                .eevdf_on_cpu_cpu
                .store(crate::privileged::smp::get_current_cpu(), Ordering::Release);
        }
    }

    user_proc_enter_by_pid(pid);
}
