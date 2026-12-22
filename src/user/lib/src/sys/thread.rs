//! 模块 `thread`。

use super::process::proc_exit;
use super::{
    FUTEX_PRIVATE_FLAG, FUTEX_WAIT, FUTEX_WAIT_BITSET, FUTEX_WAKE, SYS_CLONE, SYS_EXIT_GROUP,
    SYS_FUTEX, SYS_GETTID, SYS_RSEQ, SYS_SET_TID_ADDRESS, SYS_TGKILL, ThreadEntry, Timespec,
    arg_bits, asm, sys0, sys1, sys3, sys4, sys5,
};

#[must_use]
pub fn gettid() -> i64 {
    // SAFETY: S 类 — 无参数, 门只搬运编号; 内核返回当前线程 ID 数值.
    unsafe { sys0(SYS_GETTID) }
}

/// `set_tid_address(tidptr)` — 登记线程退出时清零并 futex 唤醒的用户地址.
///
/// `tidptr` 为 0 表示取消登记. 入口不要求地址可写 (与 Linux 一致), 坏地址只在
/// 退出清理时静默跳过; 返回当前线程 TID.
/// `rseq` 扩展用户区（Linux 6.x feature 布局，总 33 字节）.
///
/// 偏移：`cpu_id_start@0`、`cpu_id@4`、`rseq_cs@8`、`flags@16`、
/// `node_id@20`、`mm_cid@24`；按 ABI 要求 32 字节对齐.
#[repr(C, align(32))]
pub struct Rseq {
    /// 上次运行时的 CPU 编号（启动值）.
    pub cpu_id_start: u32,
    /// 当前 CPU 编号；`u32::MAX` 表示未初始化.
    pub cpu_id: u32,
    /// 指向当前 `rseq_cs` 临界区描述（未使用时为 0）.
    pub rseq_cs: u64,
    /// 注册标志（当前必须为 0）.
    pub flags: u32,
    /// 当前 CPU 所属 NUMA 节点.
    pub node_id: u32,
    /// 地址空间内唯一并发标识（per-mm 小整数，非线程 PID）.
    pub mm_cid: u32,
    /// 补齐到 Linux `RSEQ_FEATURE_SIZE`（33 字节）以上的安全容量.
    pub pad: [u8; 36],
}

impl Rseq {
    /// 返回全零初始化、满足 32 字节对齐的探针区域.
    #[must_use]
    pub const fn zeroed() -> Self {
        Self {
            cpu_id_start: 0,
            cpu_id: 0,
            rseq_cs: 0,
            flags: 0,
            node_id: 0,
            mm_cid: 0,
            pad: [0; 36],
        }
    }
}

/// `rseq(area, len, flags, sig)` — 注册/注销当前线程的 `rseq` 用户区.
///
/// `area` 必须 32 字节对齐且至少 `len` 字节可读写；`flags=1` 为注销.
#[must_use]
pub fn rseq(area: *mut Rseq, len: u32, flags: u32, sig: u32) -> i64 {
    // SAFETY: R 类 — 内核先校验指针非零、32 字节对齐与 [area, area+len) 用户可读写，
    // 再写入 CPU/扩展字段；调用方契约保证 area 有效且生命周期覆盖本次调用.
    unsafe {
        sys4(
            SYS_RSEQ,
            area as u64,
            u64::from(len),
            u64::from(flags),
            u64::from(sig),
        )
    }
}

#[must_use]
pub fn set_tid_address(tidptr: *mut u32) -> i64 {
    // SAFETY: R 类 — 内核入口只保存地址数值, 不在 syscall 内解引用; 地址有效性
    // 由调用方契约承担, 退出清理路径会自行校验映射/可写性后再写.
    unsafe { sys1(SYS_SET_TID_ADDRESS, tidptr as u64) }
}

/// `thread_trampoline` — 子线程分支的落点 (仅由 `clone_thread` 的汇编跳入).
///
/// 入口函数返回后只终止本线程 (`SYS_EXIT`): K-06 起 `exit` 是单 TCB 退出,
/// 组内其余线程不受影响; 整组退出由 `exit_group` 表达.
///
/// `pub` 而非私有: 本函数只被 `asm!` 的 `sym` 操作数引用, 若为私有项则不构成
/// 任何 Rust 调用边, 会被 `dead_code` 判为孤儿 (F9 禁止用属性压制).
///
/// # Safety
/// `entry` 必须是可调用入口 (内核态/用户态函数指针契约由调用方保证).
pub unsafe extern "C" fn thread_trampoline(entry: ThreadEntry, arg: u64) -> ! {
    // SAFETY: entry/arg 由 clone_thread 经被调用者保存寄存器偷渡后原样传入,
    // clone_thread 的 Safety 契约保证 entry 是合法的 ThreadEntry.
    unsafe { entry(arg) };
    proc_exit(0)
}

/// `clone` 的线程创建包装 — 父线程返回子 TID, 子线程不返回本函数.
///
/// ## 为什么子分支必须在汇编块内跳转
///
/// 内核把父线程**陷入时**的完整寄存器帧复制给子线程, 仅改写
/// `rax`/`x0` = 0 与栈指针 = `child_stack`. 子线程若继续执行本函数 syscall
/// 之后的 Rust 代码, 其 `rsp` 已是一条全新栈, 而编译器生成的溢出槽读写用的
/// 是继承来的 `rbp` (指向父线程栈) —— 父线程此刻正在别的核上改写同一批槽位,
/// "返回值为 0" 的判定随时可能被父线程的写入翻转. 故子分支在 `asm!` 内部
/// 直接跳入 `thread_trampoline`, 一步不落回 Rust 序言/收尾.
///
/// ## 入口与参数如何送到子线程
///
/// syscall 入参寄存器 (x86_64 `rdi/rsi/rdx/r10/r8`, aarch64 `x0..x4`, 编号在
/// aarch64 `x8`) 在子线程里装的是 clone 自己的参数, 不能用来带 `entry`. 被调用者保存寄存器
/// (x86_64 `r12/r13`, aarch64 `x21/x22`) 由 `proc_save_user_regs*` 写入进程
/// 上下文并随 clone 整体复制, 故用它们偷渡.
///
/// # Safety
/// `child_stack` 必须 16 字节对齐且指向 `flags` 所许可的可写内存 (内核会校验
/// 对齐); `entry`/`arg` 按 `ThreadEntry` 契约使用; `parent_tid`/`child_tid`
/// 仅在 `flags` 带对应 `CLONE_*_TID` 位时被内核写入, 传 0 表示不用.
///
/// 返回值: 父线程 = 子 TID (>0) 或负 `Errno`; 子线程不执行返回路径.
#[cfg(target_arch = "x86_64")]
pub unsafe fn clone_thread(
    flags: u64,
    child_stack: u64,
    parent_tid: *mut i32,
    child_tid: *mut u32,
    tls: u64,
    entry: ThreadEntry,
    arg: u64,
) -> i64 {
    let ret: i64;
    // SAFETY: 本块是 clone(2) 的裸 syscall 序列. 入参寄存器按 Edgine x86_64
    // syscall ABI 布置 (rdi/rsi/rdx/r10/r8 = flags/stack/ptid/ctid/tls);
    // `syscall` 破坏 rcx/r11, 以 out 声明; r12/r13 只在本块内被子分支读取,
    // 用 inlateout 显式声明为被改写, 阻止 LLVM 把存活值放这两格.
    // 子分支改写 rsp (跳到 trampoline 前补一个伪返回地址槽维持 SysV 对齐),
    // 故不声明 nomem/nostack.
    unsafe {
        asm!(
            "syscall",
            "test rax, rax",
            "jne 2f",
            // 子线程: rdi/rsi 此刻是 clone 的 flags/stack, 换成 trampoline 的入参
            "sub rsp, 8",
            "mov rdi, r12",
            "mov rsi, r13",
            "jmp {tramp}",
            "2:",
            tramp = sym thread_trampoline,
            in("rax") SYS_CLONE,
            in("rdi") flags,
            in("rsi") child_stack,
            in("rdx") parent_tid as u64,
            in("r10") child_tid as u64,
            in("r8") tls,
            inlateout("r12") entry => _,
            inlateout("r13") arg => _,
            lateout("rax") ret,
            out("rcx") _,
            out("r11") _,
        );
    }
    ret
}

/// `clone` 的线程创建包装 (aarch64) — 语义同 x86_64 版.
///
/// aarch64 侧 `x21/x22` 映射到进程上下文的 `r13/r12` 槽 (见
/// `proc_save_user_regs_aarch64`), 随 clone 整体复制并在首次进入 EL0 前恢复;
/// `x8..x18` 不入上下文 (首次被调度时不保证是父线程的值), `x19/x20` 被 LLVM
/// 保留为内部用量 (不可作 inline asm 操作数), 故二者都不可用于偷渡.
///
/// # Safety
/// 同 x86_64 版: `child_stack` 16 字节对齐且可写, `entry`/`arg` 遵守
/// `ThreadEntry` 契约, `parent_tid`/`child_tid` 仅在对应 `CLONE_*_TID` 位下使用.
#[cfg(target_arch = "aarch64")]
pub unsafe fn clone_thread(
    flags: u64,
    child_stack: u64,
    parent_tid: *mut i32,
    child_tid: *mut u32,
    tls: u64,
    entry: ThreadEntry,
    arg: u64,
) -> i64 {
    let ret: i64;
    // SAFETY: Linux aarch64 ABI: 编号在 x8, 参数在 x0..x4; 子分支把 entry/arg
    // 搬到 x0/x1 后跳入 trampoline, 不回落到父路径. AAPCS64 要求 SP 16 字节
    // 对齐: child_stack 已由内核校验, 无需再调整.
    unsafe {
        asm!(
            "svc #0",
            "cbnz x0, 2f",
            "mov x0, x21",
            "mov x1, x22",
            "b {tramp}",
            "2:",
            tramp = sym thread_trampoline,
            in("x8") SYS_CLONE,
            inlateout("x0") flags => ret,
            in("x1") child_stack,
            in("x2") parent_tid as u64,
            // aarch64 legacy clone ABI 的第 4/5 参是 (tls, child_tid), 与
            // x86_64 的 (child_tid, tls) 相反; 内核分发按架构还原同一顺序.
            in("x3") tls,
            in("x4") child_tid as u64,
            inlateout("x21") entry => _,
            inlateout("x22") arg => _,
        );
    }
    ret
}

/// `futex(uaddr, op, val, timeout_or_uaddr2, val2)` — 内核支持面的直通入口.
///
/// op 的高位标志 (`FUTEX_PRIVATE_FLAG`) 由内核 `futex_base_op` 剥掉后再分派.
#[must_use]
pub fn futex(uaddr: *const u32, op: i32, val: i32, aux: u64, val2: u32) -> i64 {
    // SAFETY: R 类 — 调用方契约: uaddr 指向一个 **4 字节对齐**的 AtomicU32
    // (内核 futex_validate_uaddr 拒空指针与未对齐地址, 再以 AtomicU32 Acquire
    // 读该字), 该字在调用期间存活且其值由调用方以原子操作维护; 本层只搬运
    // 指针值, 从不解引用. aux 的语义随 op 变: WAIT_BITSET 下指向 16 字节
    // Timespec (内核 check_user_buf(ptr, 16) 后只读一次, 传 0 = 无超时),
    // REQUEUE 下是第二个 futex 字地址, WAIT/WAKE 下内核忽略 (本库传 0).
    // op / val / val2 均为数值.
    unsafe {
        sys5(
            SYS_FUTEX,
            uaddr as u64,
            arg_bits(i64::from(op)),
            arg_bits(i64::from(val)),
            aux,
            u64::from(val2),
        )
    }
}

/// 等待 `*word == val` (相等则入睡), 带 `FUTEX_PRIVATE_FLAG`.
///
/// 返回 0 = 被唤醒; 负值 = `-Errno` (值不等时为 `-EAGAIN`).
#[must_use]
pub fn futex_wait(word: &core::sync::atomic::AtomicU32, val: u32) -> i64 {
    futex(
        core::ptr::from_ref(word).cast::<u32>(),
        FUTEX_WAIT | FUTEX_PRIVATE_FLAG,
        val.cast_signed(),
        0,
        0,
    )
}

/// 带**绝对**超时的等待 (`FUTEX_WAIT_BITSET | FUTEX_PRIVATE_FLAG`).
///
/// `timeout` 是 `CLOCK_MONOTONIC` 绝对时刻 (秒 + 纳秒, 与 `clock_gettime` 同
/// 时基); 到期由内核兜底唤醒并返回 `-ETIMEDOUT` (Linux errno 110). 位集参数取
/// 全 1, 即不按位过滤 (与 `FUTEX_WAKE_BITSET` 全体唤醒对称).
#[must_use]
pub fn futex_wait_bitset(
    word: &core::sync::atomic::AtomicU32,
    val: u32,
    timeout: &Timespec,
) -> i64 {
    futex(
        core::ptr::from_ref(word).cast::<u32>(),
        FUTEX_WAIT_BITSET | FUTEX_PRIVATE_FLAG,
        val.cast_signed(),
        core::ptr::from_ref(timeout) as u64,
        u32::MAX,
    )
}

/// 唤醒至多 `count` 个等待 `word` 的线程, 返回实际唤醒数 (负值 = `-Errno`).
#[must_use]
pub fn futex_wake(word: &core::sync::atomic::AtomicU32, count: u32) -> i64 {
    futex(
        core::ptr::from_ref(word).cast::<u32>(),
        FUTEX_WAKE | FUTEX_PRIVATE_FLAG,
        count.cast_signed(),
        0,
        0,
    )
}

/// `exit_group(code)` — 终止整个线程组 (K-06: 组退出码 first-writer-wins).
pub fn exit_group(code: i32) -> ! {
    // SAFETY: S 类 — 唯一参数是退出码数值; 内核终止整个线程组后不再返回本
    // 进程, 故下面的兜底循环只在 syscall 意外返回时到达.
    unsafe {
        sys1(SYS_EXIT_GROUP, arg_bits(i64::from(code)));
    }
    loop {
        if cfg!(target_arch = "x86_64") {
            // SAFETY: hlt 不访存也不改通用寄存器, 故 nomem/nostack 成立; 仅在
            // SYS_EXIT_GROUP 意外返回时到达, 用户态执行 hlt 若触发 #GP 由内核
            // 异常路径终止本进程, 不构成内存不安全.
            unsafe {
                asm!("hlt", options(nomem, nostack));
            }
        } else {
            // SAFETY: wfi 不访存也不改通用寄存器, 故 nomem/nostack 成立; 仅在
            // SYS_EXIT_GROUP 意外返回时到达, 用户态执行 wfi 若被陷入则由内核
            // 异常路径处置, 不构成内存不安全.
            unsafe {
                asm!("wfi", options(nomem, nostack));
            }
        }
    }
}

/// `tgkill(tgid, tid, sig)` — 向线程组内指定线程投递信号 (`sig == 0` 仅作存在性探测).
#[must_use]
pub fn tgkill(tgid: i32, thread_id: i32, sig: i32) -> i64 {
    // SAFETY: S 类 — 三参全是数值 (线程组 ID / 线程 ID / 信号号); 内核按数值
    // 定位线程并置信号位, 不访存用户内存.
    unsafe {
        sys3(
            SYS_TGKILL,
            arg_bits(i64::from(tgid)),
            arg_bits(i64::from(thread_id)),
            arg_bits(i64::from(sig)),
        )
    }
}
