//! 模块 `process`。

#[cfg(target_arch = "aarch64")]
use super::{ARCH_GET_FS, ARCH_SET_FS, SYS_CLONE, SYS_DUP3, SYS_PIPE2, sys5};
#[cfg(target_arch = "x86_64")]
use super::{SYS_ARCH_PRCTL, SYS_DUP2, SYS_FORK, SYS_PIPE};
use super::{
    SYS_DUP, SYS_EXECVE, SYS_EXIT, SYS_GETEUID, SYS_GETPGID, SYS_GETPID, SYS_GETUID, SYS_KILL,
    SYS_RT_SIGACTION, SYS_SCHED_YIELD, SYS_SETPGID, SYS_SETSID, SYS_SGEG_CHANGE_PASSWORD,
    SYS_SGEG_CREATE_FIRST, SYS_SGEG_GET_PWM, SYS_SGEG_LOGIN, SYS_SGEG_LOGOUT, SYS_SYNC, SYS_UMASK,
    SYS_WAIT4, arg_bits, asm, ret_i32, ret_u32, sys0, sys1, sys2, sys3,
};

#[must_use]
pub fn getpid() -> u64 {
    // SAFETY: S 类 — 无参数, 内核只读当前进程控制块, 不写用户内存.
    unsafe { sys0(SYS_GETPID).cast_unsigned() }
}

#[must_use]
pub fn fork() -> u64 {
    #[cfg(target_arch = "x86_64")]
    // SAFETY: S 类 — 无指针参数; 子进程地址空间由内核复制父页表建立, 用户侧
    // 无内存被本次陷入改写, 返回值 (父=子 pid / 子=0) 是标量.
    unsafe {
        sys0(SYS_FORK).cast_unsigned()
    }
    #[cfg(target_arch = "aarch64")]
    // SAFETY: S 类 — aarch64 无 fork，以 clone(flags=SIGCHLD, stack=0,
    // ptid=0, tls=0, ctid=0) 表达 fork 语义；参数均为标量，无用户指针.
    unsafe {
        sys5(SYS_CLONE, 17, 0, 0, 0, 0).cast_unsigned()
    }
}

#[must_use]
pub fn getuid() -> u32 {
    // SAFETY: S 类 — 无参数, 内核只读当前凭证, 不写用户内存.
    unsafe { ret_u32(sys0(SYS_GETUID)) }
}

#[must_use]
pub fn geteuid() -> u32 {
    // SAFETY: S 类 — 无参数, 内核只读当前有效凭证, 不写用户内存.
    unsafe { ret_u32(sys0(SYS_GETEUID)) }
}

pub fn sched_yield() {
    // SAFETY: S 类 — 无参数，编号取自目标架构原生表，内核只重排调度队列.
    unsafe {
        sys0(SYS_SCHED_YIELD);
    }
}

pub fn sync() {
    // SAFETY: S 类 — 无参数, 内核只回写自己的文件系统缓存, 不触碰用户内存.
    unsafe {
        sys0(SYS_SYNC);
    }
}

/// `arch_prctl(code, addr)` — 用户态 TLS 基址读写.
///
/// `ARCH_SET_FS` 立即写当前进程的 TLS 基址寄存器 (x86_64 `IA32_FS_BASE` /
/// aarch64 `TPIDR_EL0`); `ARCH_GET_FS` 把当前基址写入 `addr` 指向的 `u64`.
#[must_use]
pub fn arch_prctl(code: u64, addr: u64) -> i64 {
    #[cfg(target_arch = "x86_64")]
    // SAFETY: R 类 — code 是标量子码; addr 在 ARCH_SET_FS 下只是基址数值 (内核
    // 不访存), 在 ARCH_GET_FS 下须指向调用方持有的可写 u64 (内核 write_u64_to_user
    // 先校验 8 字节用户区间再写), 该契约由调用方承担, 见本函数 doc.
    unsafe {
        sys2(SYS_ARCH_PRCTL, code, addr)
    }
    #[cfg(target_arch = "aarch64")]
    // SAFETY: Linux aarch64 无 arch_prctl 号；用户态直接读写 TPIDR_EL0。
    // ARCH_SET_FS: addr 为 TLS 基址标量；ARCH_GET_FS: addr 按调用方契约指向
    // 可写 u64。内核调度切走前会回读 TPIDR_EL0 收回 Process::tls_base。
    unsafe {
        match code {
            ARCH_SET_FS => {
                asm!("msr tpidr_el0, {}", in(reg) addr, options(nomem, nostack));
                0
            }
            ARCH_GET_FS => {
                let base: u64;
                asm!("mrs {}, tpidr_el0", out(reg) base, options(nomem, nostack));
                core::ptr::write(addr as *mut u64, base);
                0
            }
            _ => -22,
        }
    }
}

// ============================================================
// Edgine 兼容 wrapper — 保留原有语义，内部映射到 POSIX/PWM 编号
// ============================================================

/// `execve(path, argv, envp)` — 映像替换; argv/envp 均以 `NULL` 指针结尾.
///
/// `envp` 为空切片时传空指针 (内核视为空环境), 否则须由调用方保证数组以
/// `core::ptr::null()` 终止.
#[must_use]
pub fn proc_exec(path: &[u8], argv: &[*const u8], envp: &[*const u8]) -> i64 {
    // 空切片 as_ptr 返回非空悬垂指针, 内核会按数组解析; 空向量必须显式传 NULL.
    let argv_ptr = if argv.is_empty() {
        0
    } else {
        argv.as_ptr() as u64
    };
    let envp_ptr = if envp.is_empty() {
        0
    } else {
        envp.as_ptr() as u64
    };
    // SAFETY: P + R 类 — path 指针取自活借用 (NUL 结尾由调用方保证, 内核有界
    // 扫描); argv/envp 非空时是 NULL 结尾的指针数组 (doc 契约), 空时上面已显式
    // 传 0 而非空切片的悬垂指针. 成功则映像被替换不返回, 失败返回时借用仍存活.
    unsafe { sys3(SYS_EXECVE, path.as_ptr() as u64, argv_ptr, envp_ptr) }
}

pub fn proc_exit(code: i32) -> ! {
    // SAFETY: S 类 — 只有退出码标量; 内核终止本线程后不返回用户态, 故下面的
    // 兜底循环正常路径不可达.
    unsafe {
        sys1(SYS_EXIT, arg_bits(i64::from(code)));
    }
    loop {
        if cfg!(target_arch = "x86_64") {
            // SAFETY: hlt 不访存也不改通用寄存器, 故 nomem/nostack 成立; 仅在
            // SYS_EXIT 意外返回时到达, 用户态执行 hlt 若触发 #GP 由内核异常路径
            // 终止本进程, 不构成内存不安全.
            unsafe {
                asm!("hlt", options(nomem, nostack));
            }
        } else {
            // SAFETY: wfi 不访存也不改通用寄存器, 故 nomem/nostack 成立; 仅在
            // SYS_EXIT 意外返回时到达. 本内核 SCTLR_EL1 只置 M/C/I 三位 (NTWI=0),
            // 故 EL0 执行 wfi 会陷入 EL1 走 sync_exception_handler (非 SVC 分支),
            // 由内核异常路径处置, 不构成内存不安全.
            unsafe {
                asm!("wfi", options(nomem, nostack));
            }
        }
    }
}

#[must_use]
pub fn proc_get_pwm() -> u64 {
    // SAFETY: S 类 — 无参数, 内核只读当前主体标识, 不写用户内存.
    unsafe { sys0(SYS_SGEG_GET_PWM).cast_unsigned() }
}

pub fn proc_yield() {
    // SAFETY: S 类 — 无参数，编号取自目标架构原生表，内核只重排调度队列.
    unsafe {
        sys0(SYS_SCHED_YIELD);
    }
}

pub fn pipe_create(fds: &mut [i32; 2]) -> i32 {
    #[cfg(target_arch = "x86_64")]
    // SAFETY: T 类 — 指针取自定长数组活借用, 内核恰写 2 个 i32 (读端/写端 fd),
    // 与数组容量一致, 不存在越界面.
    unsafe {
        ret_i32(sys1(SYS_PIPE, fds.as_mut_ptr() as u64))
    }
    #[cfg(target_arch = "aarch64")]
    // SAFETY: T 类 — 同 x86_64；aarch64 走 pipe2(fds, 0).
    unsafe {
        ret_i32(sys2(SYS_PIPE2, fds.as_mut_ptr() as u64, 0))
    }
}

#[must_use]
pub fn dup_fd(oldfd: i32) -> i32 {
    // SAFETY: S 类 — 只有 fd 标量, 内核只操作自己的 fd 表.
    unsafe { ret_i32(sys1(SYS_DUP, arg_bits(i64::from(oldfd)))) }
}

#[must_use]
pub fn dup2_fd(oldfd: i32, newfd: i32) -> i32 {
    #[cfg(target_arch = "x86_64")]
    // SAFETY: S 类 — 两个 fd 都是标量, 无指针跨边界.
    unsafe {
        ret_i32(sys2(
            SYS_DUP2,
            arg_bits(i64::from(oldfd)),
            arg_bits(i64::from(newfd)),
        ))
    }
    #[cfg(target_arch = "aarch64")]
    // SAFETY: S 类 — aarch64 走 dup3(old, new, 0); old==new 时 dup2 应原样返回
    // newfd (dup3 会 EINVAL), 先按 dup2 语义短路.
    unsafe {
        if oldfd == newfd {
            newfd
        } else {
            ret_i32(sys3(
                SYS_DUP3,
                arg_bits(i64::from(oldfd)),
                arg_bits(i64::from(newfd)),
                0,
            ))
        }
    }
}

#[must_use]
pub fn wait_pid(pid: i32) -> i64 {
    // SAFETY: S 类 — status/options 显式传 0, 内核不写任何用户内存, 只返回标量.
    unsafe { sys3(SYS_WAIT4, arg_bits(i64::from(pid)), 0, 0) }
}

/// `wait4(pid, &status, 0)` — 回收子进程并取回 `wstatus`.
///
/// 返回值语义与 [`wait_pid`] 一致 (成功 = 被回收子进程 pid); `status` 由内核
/// 按 `exit_code << 8` 写入 (无信号位), 判正常退出用 `status == 0`.
#[must_use]
pub fn wait_pid_status(pid: i32, status: &mut i32) -> i64 {
    // SAFETY: T 类 — 指针由 from_mut 从 status 活借用取得, 内核只写一个 i32
    // (exit_code << 8), 与借用对象大小一致; 借用存活至 syscall 返回.
    unsafe {
        sys3(
            SYS_WAIT4,
            arg_bits(i64::from(pid)),
            core::ptr::from_mut(status) as u64,
            0,
        )
    }
}

/// `wait4(pid, &status, options)` — 带显式 options 的等待.
///
/// 用于 `WUNTRACED`(0x2) / `WCONTINUED`(0x8) 这类作业控制等待; 返回值语义同
/// [`wait_pid_status`]: 成功返回发生事件的子进程 pid, `WNOHANG` 下无事件返回 0.
#[must_use]
pub fn wait_pid_options(pid: i32, status: &mut i32, options: i32) -> i64 {
    // SAFETY: T 类 — 同 wait_pid_status: from_mut 活借用, 内核只写一个 i32;
    // options 是 S 类标量.
    unsafe {
        sys3(
            SYS_WAIT4,
            arg_bits(i64::from(pid)),
            core::ptr::from_mut(status) as u64,
            arg_bits(i64::from(options)),
        )
    }
}

/// `wait4(pid, &status, WNOHANG)` — 非阻塞回收.
///
/// 子进程仍在运行时返回 0; 调用方自行按墙钟时间决定何时放弃等待.
#[must_use]
pub fn wait_pid_status_nohang(pid: i32, status: &mut i32) -> i64 {
    const WNOHANG: i32 = 1;
    // SAFETY: T 类 — 同 wait_pid_status: from_mut 活借用, 内核只写一个 i32;
    // WNOHANG 是 S 类标量, 子进程未退出时内核不写 status 直接返 0.
    unsafe {
        sys3(
            SYS_WAIT4,
            arg_bits(i64::from(pid)),
            core::ptr::from_mut(status) as u64,
            arg_bits(i64::from(WNOHANG)),
        )
    }
}

#[must_use]
pub fn auth_login(n: &[u8], p: &[u8]) -> i64 {
    // SAFETY: P 类 — 两串各取自一个活借用, NUL 结尾由调用方保证 (eash login
    // 显式补 0); 内核 pwm_login 经 as_kstr 做 4096 字节上限扫描后按值使用,
    // 借用在整个 syscall 期间存活, 不会读到借用之外.
    unsafe { sys2(SYS_SGEG_LOGIN, n.as_ptr() as u64, p.as_ptr() as u64) }
}

pub fn auth_logout() {
    // SAFETY: S 类 — 无参数, 门只搬运编号; 内核 pwm_logout 仅改会话状态,
    // 不触碰任何用户内存.
    unsafe {
        sys0(SYS_SGEG_LOGOUT);
    }
}

#[must_use]
pub fn auth_create_first(pw: &[u8]) -> i32 {
    // SAFETY: P 类 — 口令串取自活借用且由调用方保证 NUL 结尾; 内核
    // pwm_create_first_identity 经 as_kstr 上限扫描读取, 不解引用借用之外.
    unsafe { ret_i32(sys1(SYS_SGEG_CREATE_FIRST, pw.as_ptr() as u64)) }
}

#[must_use]
pub fn auth_change_password(o: &[u8], n: &[u8]) -> i32 {
    // SAFETY: P 类 — 新旧口令各取自一个活借用, NUL 结尾由调用方保证; 内核
    // pwm_change_password 对两指针分别 as_kstr 上限扫描, 借用存活至返回.
    unsafe {
        ret_i32(sys2(
            SYS_SGEG_CHANGE_PASSWORD,
            o.as_ptr() as u64,
            n.as_ptr() as u64,
        ))
    }
}

#[must_use]
pub fn getpgid(pid: i32) -> i64 {
    // SAFETY: S 类 — 唯一参数是 pid 数值; 内核查进程表返回进程组 ID, 不访存
    // 用户内存.
    unsafe { sys1(SYS_GETPGID, arg_bits(i64::from(pid))) }
}

/// `setpgid(pid, pgid)` — 把线程组移入指定进程组 (`pgid=0` 表示新建组, 组号=pid).
/// (形参名 `target_pgid` 只为避开 `clippy::similar_names` 对 `pid`/`pgid` 的告警.)
///
/// 返回 0 成功; 负错误码 = `EINVAL`(负参数) / `ESRCH`(目标不存在) /
/// `EPERM`(跨会话或非自己/子进程). 作业控制测试用它把子进程挪到后台组.
#[must_use]
pub fn setpgid(pid: i32, target_pgid: i32) -> i64 {
    // SAFETY: S 类 — 两个参数都是数值; 内核按编号改线程组的进程组归属, 不访存
    // 用户内存.
    unsafe {
        sys2(
            SYS_SETPGID,
            arg_bits(i64::from(pid)),
            arg_bits(i64::from(target_pgid)),
        )
    }
}

#[must_use]
pub fn setsid() -> i64 {
    // SAFETY: S 类 — 无参数, 门只搬运编号; 内核仅改当前进程的会话/进程组归属.
    unsafe { sys0(SYS_SETSID) }
}

#[must_use]
pub fn umask(mask: u32) -> u32 {
    // SAFETY: S 类 — 唯一参数是掩码数值, 返回值也是数值; 内核只改当前进程的
    // umask 字段, 无用户指针解引用.
    unsafe { ret_u32(sys1(SYS_UMASK, u64::from(mask))) }
}

/// `rt_sigaction(signum, handler)` — 注册单值信号 handler.
///
/// Edgine 内核 ABI: `act` 指向一个 u64 (handler 地址); `oact = 0` 表示不查询旧值.
/// 返回 0 成功, 负错误码失败 (`EINVAL`: 非法编号或不可捕获信号).
#[must_use]
pub fn rt_sigaction(signum: i32, handler: u64) -> i64 {
    let act = handler;
    // SAFETY: T 类 — act 是本函数栈上的 u64 局部量, from_ref 取其地址, 自然
    // 对齐且存活至本函数返回 (覆盖整个 syscall); 内核 sys_rt_sigaction 先
    // check_user_buf(act, 8) 再读这 8 字节; 第三参传 0, 内核据此跳过旧值回写.
    unsafe {
        sys3(
            SYS_RT_SIGACTION,
            arg_bits(i64::from(signum)),
            core::ptr::from_ref(&act) as u64,
            0,
        )
    }
}

#[must_use]
pub fn kill(pid: i32, sig: i32) -> i32 {
    // SAFETY: S 类 — pid 与 sig 均为数值; 内核按数值查进程并置信号位, 不访存
    // 用户内存.
    unsafe {
        ret_i32(sys2(
            SYS_KILL,
            arg_bits(i64::from(pid)),
            arg_bits(i64::from(sig)),
        ))
    }
}
