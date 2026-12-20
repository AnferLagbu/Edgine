//! Edgine 用户态运行时 — POSIX 原生系统调用层
//! x86_64: syscall, rax=num, rdi=a1, rsi=a2, rdx=a3, r10=a4, r8=a5, r9=a6, rax=ret
//! aarch64: svc #0, x8=num, x0-x5=args, x0=返回 (Linux UAPI 编号)
//!
//! ## unsafe 依据单源 (逐处 `// SAFETY:` 引用本节, 不重复抄写)
//!
//! 本文件的 `unsafe` 只做一件事: 经 `sys0..sys6` 门陷入内核. 依据分两层.
//!
//! **门 G — 寄存器与 clobber 契约** (门自身的 `unsafe` 块):
//! 门只搬运寄存器值, 不访存. x86_64 的 `syscall` 由硬件破坏 `rcx` (用户 RIP)
//! 与 `r11` (用户 RFLAGS), 二者以 `out` 声明, 编译器不会把存活值放这两格;
//! 内核入口 `privileged/boot/isr.asm` 的 `syscall_entry` 压入全部 15 个通用
//! 寄存器, 返回前逐一弹回再 `iretq`, 故其余用户寄存器逐位保全. aarch64 的
//! `svc #0` 不破坏通用寄存器, 内核 `arch/aarch64/exception.rs` 的 `svc_handler`
//! 取帧 `x8` 为编号、`x0..x5` 为六个参数, 结果写回帧 `x0`; 陷入帧在入口全量
//! 保存 `x0..x30`、返回 EL0 前全量弹回, 故门只声明 `x0` 为 `lateout` 即与内核
//! 保全范围一致 (`proc/proc_ops.rs` 与 `arch/aarch64/context.rs` 的注释据此把
//! `x8..x18` 全量快照, 供 fork/clone 子进程首次进入 EL0 时恢复).
//! 参数值本身的有效性不由门承担, 见下.
//!
//! **包装层 — 按入参形态分五类** (调用门的那个 `unsafe` 块):
//! - `S` 纯标量: 无指针跨边界 (fd / pid / 编号 / 标志 / 地址数值), 内核只操作
//!   自己的对象, 用户内存不被触碰.
//! - `B` 借用缓冲: 指针与长度取自同一 `&[u8]` / `&mut [u8]` 活借用, 故
//!   `[ptr, ptr+len)` 必在本进程可访问区间内, 且借用到 syscall 返回前一直存活
//!   (内核同步完成搬运); 内核侧再经 `copy_from_user` / `copy_to_user` /
//!   `validate_user_buf` 等入口校验区间落在用户半区后才访问, 越界返 `-EFAULT`
//!   而非 panic (逐处注释写明该 syscall 实际走哪个入口).
//! - `P` 路径串: 指针取自 `&[u8]` 或 `c"..."` 字面量, NUL 结尾由调用方契约保证
//!   (各包装 doc 已写明); 内核 `glue::cstr::as_kstr` 以 4096 字节为上限扫描
//!   NUL, 不会无界读, 空指针降级为空串.
//! - `T` 结构体: `#[repr(C)]` 定长结构 (与内核同名布局同源, 多取自
//!   `edgine-abi`), 指针由 `core::ptr::from_ref` / `from_mut` 从活借用取得,
//!   大小与对齐由类型系统保证; 内核经 `write_struct_to_user` /
//!   `write_u64_to_user` 先校验用户区间再写, 或 `check_user_ptr` + 只读访问.
//! - `R` 裸指针: 包装层收 `*const` / `*mut` 或裸地址值而非借用 (调用方来自
//!   无切片的入口栈或 C 风格 ABI), 指向内存的有效性 / 容量 / 生命周期由
//!   **调用方契约**承担, 逐处在 SAFETY 注释里写明该契约; 本层不解引用,
//!   内核侧按长度校验用户区间后才访问.
use core::arch::asm;

// EGDF 用户态驱动 ABI — 与内核共用 edgine-abi 单源。
pub use edgine_abi::egdf::{
    EG_EGDF_DRIVER, EGDF_DRIVER_BIND, EGDF_DRIVER_COUNT, EGDF_DRIVER_INFO, EGDF_DRIVER_INFO_SIZE,
    EGDF_DRIVER_IRQ_ACK, EGDF_DRIVER_MAP, EGDF_DRIVER_NODE_AT, EGDF_DRIVER_UNBIND,
    EGDF_DRIVER_UNMAP, EGDF_INFO_FLAG_BOUND, EGDF_INFO_FLAG_CAPABLE, EGDF_INFO_FLAG_IRQ_MASKED,
    EGDF_INFO_FLAG_IRQ_PENDING, EGDF_INFO_FLAG_MAPPED, EgdfDriverInfo,
};

// ============================================================
// POSIX syscall 编号 — 与内核 syscall/types.rs 对应
// ============================================================

// 文件 I/O
pub const SYS_READ: u64 = 0;
pub const SYS_WRITE: u64 = 1;
pub const SYS_OPEN: u64 = 2;
pub const SYS_CLOSE: u64 = 3;
pub const SYS_FCNTL: u64 = 72;
pub const SYS_IOCTL: u64 = 16;
pub const SYS_STAT: u64 = 4;
pub const SYS_FSTAT: u64 = 5;
pub const SYS_LSEEK: u64 = 8;
pub const SYS_ACCESS: u64 = 21;
pub const SYS_PIPE: u64 = 22;
pub const SYS_DUP: u64 = 32;
pub const SYS_DUP2: u64 = 33;
pub const SYS_GETPID: u64 = 39;
pub const SYS_FORK: u64 = 57;
pub const SYS_EXECVE: u64 = 59;
pub const SYS_EXIT: u64 = 60;
pub const SYS_WAIT4: u64 = 61;
pub const SYS_UNAME: u64 = 63;
pub const SYS_GETDENTS: u64 = 78;
pub const SYS_GETCWD: u64 = 79;
pub const SYS_CHDIR: u64 = 80;
pub const SYS_RENAME: u64 = 82;
pub const SYS_MKDIR: u64 = 83;
pub const SYS_RMDIR: u64 = 84;
pub const SYS_UNLINK: u64 = 87;
/// `SYS_SYSINFO` — 系统整体信息 (内存/uptime/进程数).
pub const SYS_SYSINFO: u64 = 99;
pub const SYS_GETUID: u64 = 102;
pub const SYS_GETGID: u64 = 104;
pub const SYS_GETEUID: u64 = 107;
pub const SYS_GETEGID: u64 = 108;
pub const SYS_GETPPID: u64 = 110;
pub const SYS_PIVOT_ROOT: u64 = 155;
pub const SYS_CHROOT: u64 = 161;
pub const SYS_SYNC: u64 = 162;
pub const SYS_MOUNT: u64 = 165;
pub const SYS_TIMERFD_CREATE: u64 = 283;
pub const SYS_TIMERFD_SETTIME: u64 = 286;

// Edgine 私有 syscall (旧 SGEG 400-499, 已平移到 0x4000_0000 高位段)
pub const SYS_SGEG_LOGIN: u64 = edgine_abi::linux_syscall::PRIVATE_BASE + 400;
pub const SYS_SGEG_LOGOUT: u64 = edgine_abi::linux_syscall::PRIVATE_BASE + 401;
pub const SYS_SGEG_CREATE_IDENTITY: u64 = edgine_abi::linux_syscall::PRIVATE_BASE + 402;
pub const SYS_SGEG_CHANGE_PASSWORD: u64 = edgine_abi::linux_syscall::PRIVATE_BASE + 405;
pub const SYS_SGEG_CREATE_FIRST: u64 = edgine_abi::linux_syscall::PRIVATE_BASE + 407;
pub const SYS_SGEG_GET_PWM: u64 = edgine_abi::linux_syscall::PRIVATE_BASE + 412;
pub const SYS_AHCI_QD_WAKE: u64 = edgine_abi::linux_syscall::PRIVATE_BASE + 750;
pub const SYS_AHCI_QD_FAULT: u64 = edgine_abi::linux_syscall::PRIVATE_BASE + 751;
pub const SYS_AHCI_QD_RACE: u64 = edgine_abi::linux_syscall::PRIVATE_BASE + 752;
pub const SYS_SGEG_DISK_LIST: u64 = edgine_abi::linux_syscall::PRIVATE_BASE + 420;
pub const SYS_SGEG_DISK_INFO: u64 = edgine_abi::linux_syscall::PRIVATE_BASE + 421;
pub const SYS_SGEG_DISK_FORMAT: u64 = edgine_abi::linux_syscall::PRIVATE_BASE + 422;
pub const SYS_SGEG_DISK_PARTITION: u64 = edgine_abi::linux_syscall::PRIVATE_BASE + 423;
pub const SYS_SGEG_DISK_INSTALL: u64 = edgine_abi::linux_syscall::PRIVATE_BASE + 453;
pub const SYS_SGEG_FAT_FORMAT: u64 = edgine_abi::linux_syscall::PRIVATE_BASE + 454;
pub const SYS_SGEG_PROC_LIST: u64 = edgine_abi::linux_syscall::PRIVATE_BASE + 455;
pub const SYS_SGEG_GETHOSTNAME: u64 = edgine_abi::linux_syscall::PRIVATE_BASE + 459;
pub const SYS_SGEG_SETHOSTNAME: u64 = edgine_abi::linux_syscall::PRIVATE_BASE + 460;
pub const SYS_SGEG_REBOOT: u64 = edgine_abi::linux_syscall::PRIVATE_BASE + 462;
pub const SYS_SGEG_HOTPLUG_STATUS: u64 = edgine_abi::linux_syscall::PRIVATE_BASE + 463;
/// SGEG 私有: 导出 EEVDF 运行期观测快照 (K-07b 批3, 单一权威源 `edgine-abi`)
pub const SYS_SGEG_SCHED_SNAPSHOT: u64 = edgine_abi::sched::SYS_SGEG_SCHED_SNAPSHOT;

/// reboot 命令码 (单一权威源 `edgine-abi`): 0 = 重启, 1 = 停机.
///
/// 内核 `privileged::syscall::api::reboot_mechanism` 按同一组常量分派;
/// 两侧共用可避免"命令语义各写裸数字"的漂移 (R3 修的正是该形态的写反).
pub use edgine_abi::reboot::{REBOOT_CMD_HALT, REBOOT_CMD_RESTART};

// POSIX open flags
pub const O_RDONLY: i32 = 0;
pub const O_WRONLY: i32 = 1;
pub const O_RDWR: i32 = 2;
pub const O_CREAT: i32 = 0o100;
pub const O_TRUNC: i32 = 0o1000;
pub const TFD_NONBLOCK: i32 = 0o4000;
pub const TFD_CLOEXEC: i32 = 0o200_0000;
pub const TFD_TIMER_ABSTIME: i32 = 1;
/// `EAGAIN` (Linux 11): 非阻塞读无数据.
pub const EAGAIN: i32 = 11;

pub const FT_FILE: u8 = 0;
pub const FT_DIR: u8 = 1;
pub const FT_DEV: u8 = 2;

#[repr(C)]
pub struct UserDirEntry {
    pub node: u32,
    pub file_type: u8,
    pub name: [u8; 256],
}
#[repr(C)]
pub struct UserDiskInfo {
    pub disk_id: u32,
    pub present: u32,
    pub total_sectors: u32,
    pub sectors: u32,
    pub model: [u8; 64],
}

/// Linux `sysinfo` 的用户态结构; 与内核 `functions::proc::sysinfo::SysInfo` 同布局.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct SysInfo {
    pub uptime: i64,
    pub loads: [u64; 3],
    pub totalram: u64,
    pub freeram: u64,
    pub sharedram: u64,
    pub bufferram: u64,
    pub totalswap: u64,
    pub freeswap: u64,
    pub procs: u16,
    pub pad: [u8; 6],
    pub totalhigh: u64,
    pub freehigh: u64,
    pub mem_unit: u32,
}

// Linux `sysinfo` 的 UAPI 结构在 64 位下固定 112 B; 用户态与内核两侧各自锁定,
// 任何字段增删都会在编译期暴露.
const _: () = assert!(core::mem::size_of::<SysInfo>() == 112);

// ============================================================
// 系统调用门 — 双架构
// ============================================================

// syscall 寄存器参数: 有符号值按二补码零扩展为 u64 (与 Linux syscall ABI 位型一致, 不 panic)
fn arg_bits(v: i64) -> u64 {
    v.cast_unsigned()
}

// 内核 i64 返回值 → POSIX i32 返回面 (越界即 panic, 正常返回值恒在范围内)
fn ret_i32(v: i64) -> i32 {
    i32::try_from(v).expect("内核返回值超出 i32 范围")
}

// 内核 i64 返回值 → u32 (仅用于 uid/gid/umask 等无符号结果)
fn ret_u32(v: i64) -> u32 {
    u32::try_from(v).expect("内核返回值超出 u32 范围")
}

// 内核 i64 返回值 → isize (sendto/recvfrom 族的字节数与错误码返回面)
fn ret_isize(v: i64) -> isize {
    isize::try_from(v).expect("内核返回值超出 isize 范围")
}

#[cfg(target_arch = "x86_64")]
unsafe fn sys0(num: u64) -> i64 {
    let ret: i64;
    // SAFETY: 门 G (见模块级"unsafe 依据单源"): 仅 rax 载编号, 无参数寄存器,
    // 门本身不访存; 编号是标量, 无指针有效性问题.
    unsafe { asm!("syscall", in("rax") num, lateout("rax") ret, out("rcx") _, out("r11") _) };
    ret
}
#[cfg(target_arch = "x86_64")]
unsafe fn sys1(num: u64, a1: u64) -> i64 {
    let ret: i64;
    // SAFETY: 门 G: rax=编号, rdi=a1, 与内核取参寄存器一致; 门只搬运值不访存,
    // a1 若为指针则其有效性由调用它的包装层承担 (S/B/P/T/R 分类见模块级说明).
    unsafe {
        asm!("syscall", in("rax") num, in("rdi") a1, lateout("rax") ret, out("rcx") _, out("r11") _);
    };
    ret
}
#[cfg(target_arch = "x86_64")]
unsafe fn sys2(num: u64, a1: u64, a2: u64) -> i64 {
    let ret: i64;
    // SAFETY: 门 G: rax=编号, rdi/rsi=a1/a2; 门只搬运值不访存, 指针参数的
    // 有效性由包装层按分类承担 (见模块级说明).
    unsafe {
        asm!("syscall", in("rax") num, in("rdi") a1, in("rsi") a2, lateout("rax") ret, out("rcx") _, out("r11") _);
    };
    ret
}
#[cfg(target_arch = "x86_64")]
unsafe fn sys3(num: u64, a1: u64, a2: u64, a3: u64) -> i64 {
    let ret: i64;
    // SAFETY: 门 G: rax=编号, rdi/rsi/rdx=a1/a2/a3; 门只搬运值不访存, 指针
    // 参数的有效性由包装层按分类承担 (见模块级说明).
    unsafe {
        asm!("syscall", in("rax") num, in("rdi") a1, in("rsi") a2, in("rdx") a3, lateout("rax") ret, out("rcx") _, out("r11") _);
    };
    ret
}
#[cfg(target_arch = "x86_64")]
unsafe fn sys4(num: u64, a1: u64, a2: u64, a3: u64, a4: u64) -> i64 {
    let ret: i64;
    // SAFETY: 门 G: rax=编号, rdi/rsi/rdx/r10=a1..a4 (第 4 参走 r10 而非 rcx,
    // 因 rcx 被 syscall 硬件破坏); 门只搬运值不访存, 指针参数有效性由包装层承担.
    unsafe {
        asm!("syscall", in("rax") num, in("rdi") a1, in("rsi") a2, in("rdx") a3, in("r10") a4, lateout("rax") ret, out("rcx") _, out("r11") _);
    };
    ret
}
#[cfg(target_arch = "x86_64")]
unsafe fn sys5(num: u64, a1: u64, a2: u64, a3: u64, a4: u64, a5: u64) -> i64 {
    let ret: i64;
    // SAFETY: 门 G: rax=编号, rdi/rsi/rdx/r10/r8=a1..a5; 门只搬运值不访存,
    // 指针参数的有效性由包装层按分类承担 (见模块级说明).
    unsafe {
        asm!("syscall", in("rax") num, in("rdi") a1, in("rsi") a2, in("rdx") a3, in("r10") a4, in("r8") a5, lateout("rax") ret, out("rcx") _, out("r11") _);
    };
    ret
}
#[cfg(target_arch = "x86_64")]
unsafe fn sys6(num: u64, a1: u64, a2: u64, a3: u64, a4: u64, a5: u64, a6: u64) -> i64 {
    let ret: i64;
    // SAFETY: 门 G: rax=编号, rdi/rsi/rdx/r10/r8/r9=a1..a6 (六参全显式布置,
    // 不留残留寄存器被内核误采); 门只搬运值不访存, 指针参数有效性由包装层承担.
    unsafe {
        asm!("syscall", in("rax") num, in("rdi") a1, in("rsi") a2, in("rdx") a3, in("r10") a4, in("r8") a5, in("r9") a6, lateout("rax") ret, out("rcx") _, out("r11") _);
    };
    ret
}

#[cfg(target_arch = "aarch64")]
#[inline]
fn abi_nr(canonical: u64) -> u64 {
    edgine_abi::linux_syscall::canonical_to_aarch64(canonical)
}

#[cfg(target_arch = "aarch64")]
unsafe fn sys0(num: u64) -> i64 {
    let ret: i64;
    let num = abi_nr(num);
    // SAFETY: 门 G (见模块级"unsafe 依据单源"): Linux aarch64 约定 x8 载编号,
    // 无参数寄存器; svc #0 不破坏通用寄存器, 内核只把结果写回帧 x0.
    unsafe { asm!("svc #0", in("x8") num, lateout("x0") ret) };
    ret
}
#[cfg(target_arch = "aarch64")]
unsafe fn sys1(num: u64, a1: u64) -> i64 {
    let ret: i64;
    let num = abi_nr(num);
    // SAFETY: 门 G: x8=编号, x0=a1, 与 Linux aarch64 入口一致; 门只搬运值
    // 不访存, a1 若为指针则其有效性由包装层承担 (分类见模块级说明).
    unsafe { asm!("svc #0", in("x8") num, inlateout("x0") a1 => ret) };
    ret
}
#[cfg(target_arch = "aarch64")]
unsafe fn sys2(num: u64, a1: u64, a2: u64) -> i64 {
    let ret: i64;
    let num = abi_nr(num);
    // SAFETY: 门 G: x8=编号, x0/x1=a1/a2; 门只搬运值不访存, 指针参数的有效性
    // 由包装层按分类承担 (见模块级说明).
    unsafe { asm!("svc #0", in("x8") num, inlateout("x0") a1 => ret, in("x1") a2) };
    ret
}
#[cfg(target_arch = "aarch64")]
unsafe fn sys3(num: u64, a1: u64, a2: u64, a3: u64) -> i64 {
    let ret: i64;
    let num = abi_nr(num);
    // SAFETY: 门 G: x8=编号, x0/x1/x2=a1/a2/a3; 门只搬运值不访存, 指针参数的
    // 有效性由包装层按分类承担 (见模块级说明).
    unsafe {
        asm!("svc #0", in("x8") num, inlateout("x0") a1 => ret, in("x1") a2, in("x2") a3);
    };
    ret
}
#[cfg(target_arch = "aarch64")]
unsafe fn sys4(num: u64, a1: u64, a2: u64, a3: u64, a4: u64) -> i64 {
    let ret: i64;
    let num = abi_nr(num);
    // SAFETY: 门 G: x8=编号, x0..x3=a1..a4; 门只搬运值不访存, 指针参数的
    // 有效性由包装层按分类承担 (见模块级说明).
    unsafe {
        asm!("svc #0", in("x8") num, inlateout("x0") a1 => ret, in("x1") a2, in("x2") a3, in("x3") a4);
    };
    ret
}
#[cfg(target_arch = "aarch64")]
unsafe fn sys5(num: u64, a1: u64, a2: u64, a3: u64, a4: u64, a5: u64) -> i64 {
    let ret: i64;
    let num = abi_nr(num);
    // SAFETY: 门 G: x8=编号, x0..x4=a1..a5; 门只搬运值不访存, 指针参数的有效性
    // 由包装层按分类承担 (见模块级说明).
    unsafe {
        asm!("svc #0", in("x8") num, inlateout("x0") a1 => ret, in("x1") a2, in("x2") a3, in("x3") a4, in("x4") a5);
    };
    ret
}
#[cfg(target_arch = "aarch64")]
unsafe fn sys6(num: u64, a1: u64, a2: u64, a3: u64, a4: u64, a5: u64, a6: u64) -> i64 {
    let ret: i64;
    let num = abi_nr(num);
    // SAFETY: 门 G: x8=编号, x0..x5=a1..a6 (六参全显式布置); 门只搬运值不访存,
    // 指针参数的有效性由包装层承担 (见模块级说明).
    unsafe {
        asm!("svc #0", in("x8") num, inlateout("x0") a1 => ret, in("x1") a2, in("x2") a3, in("x3") a4, in("x4") a5, in("x5") a6);
    };
    ret
}

// ============================================================
// 用户态 TLS 基址 (arch_prctl) — 常量单一权威源 `edgine-abi`
// ============================================================

pub use edgine_abi::arch_prctl::{ARCH_GET_FS, ARCH_SET_FS, SYS_ARCH_PRCTL};

// ============================================================
// 新增 POSIX syscall wrapper
// ============================================================

pub const SYS_TRUNCATE: u64 = 76;

pub const SYS_FTRUNCATE: u64 = 77;

pub const SYS_FSYNC: u64 = 170;

pub const SYS_GETPGID: u64 = 121;

pub const SYS_SETPGID: u64 = 109;

pub const SYS_SETSID: u64 = 112;

pub const SYS_NANOSLEEP: u64 = 35;

pub const SYS_RT_SIGACTION: u64 = 13;

pub const SYS_RT_SIGPROCMASK: u64 = 14;

pub const SYS_UMASK: u64 = 95;

pub const SYS_CLOCK_GETTIME: u64 = 228;

// WASI P2 需要、但既有用户库尚未包过的 Linux 号位 (与内核 types.rs 同源)
pub const SYS_LSTAT: u64 = 6;

pub const SYS_PREAD64: u64 = 17;

pub const SYS_PWRITE64: u64 = 18;

pub const SYS_LINK: u64 = 86;

pub const SYS_CHMOD: u64 = 90;

pub const SYS_FCHMOD: u64 = 91;

pub const SYS_SYMLINK: u64 = 88;

pub const SYS_READLINK: u64 = 89;

pub const SYS_UTIMENSAT: u64 = 280;

pub const SYS_GETRANDOM: u64 = 318;

/// POSIX 时钟 ID: 自启动单调时钟 (只读) — 与内核 `functions::timer::clock` 同值.
pub const CLOCK_REALTIME: i32 = 0;

pub const CLOCK_MONOTONIC: i32 = 1;

/// 线程族 syscall 编号与 `clone` 标志位 — 单一权威源 `edgine-abi`.
pub use edgine_abi::thread::{
    CLONE_CHILD_CLEARTID, CLONE_CHILD_SETTID, CLONE_FILES, CLONE_FS, CLONE_PARENT_SETTID,
    CLONE_SETTLS, CLONE_SIGHAND, CLONE_THREAD, CLONE_VM, FUTEX_PRIVATE_FLAG, FUTEX_REQUEUE,
    FUTEX_WAIT, FUTEX_WAIT_BITSET, FUTEX_WAKE, FUTEX_WAKE_BITSET, SYS_CLONE, SYS_EXIT_GROUP,
    SYS_FUTEX, SYS_GETTID, SYS_KILL, SYS_SET_TID_ADDRESS, SYS_TGKILL,
};

// wasm 运行时私有 syscall 段 (766-779) 已随 P4 退役删除: wasm 进程一律经
// userspace wasmi (`/bin/wasmrun`) 执行, 用户库不再需要 `EG_WASM_*` 包装.

#[repr(C)]
pub struct Timespec {
    pub tv_sec: i64,
    pub tv_nsec: i64,
}

/// `itimerspec` — 与内核 `functions::fs::timerfd::Itimerspec` 同布局.
#[repr(C)]
pub struct Itimerspec {
    pub interval_sec: i64,
    pub interval_nsec: i64,
    pub value_sec: i64,
    pub value_nsec: i64,
}

// ============================================================
// 热插拔状态查询
// ============================================================

// ============================================================
// 帧缓冲设备 (FB syscalls — Edgine 私有, 与内核 720-722 对齐)
// ============================================================

pub const SYS_FB_OPEN: u64 = edgine_abi::linux_syscall::PRIVATE_BASE + 720;

pub const SYS_FB_MMAP: u64 = edgine_abi::linux_syscall::PRIVATE_BASE + 721;

pub const SYS_FB_RELEASE: u64 = edgine_abi::linux_syscall::PRIVATE_BASE + 722;

#[repr(C)]
pub struct FbInfo {
    pub phys_addr: u64,
    pub size: u64,
    pub width: u32,
    pub height: u32,
    pub pitch: u32,
    pub bpp: u8,
    pub reserved: [u8; 3],
}

// ============================================================
// 网络 socket syscall 常量 — 与内核 syscall/types.rs 对应
// ============================================================

pub const SYS_SOCKET: u64 = 41;

pub const SYS_CONNECT: u64 = 42;

pub const SYS_ACCEPT: u64 = 43;

pub const SYS_SENDTO: u64 = 44;

pub const SYS_RECVFROM: u64 = 45;

pub const SYS_SENDMSG: u64 = 46;

pub const SYS_RECVMSG: u64 = 47;

pub const SYS_SHUTDOWN: u64 = 48;

pub const SYS_BIND: u64 = 49;

pub const SYS_LISTEN: u64 = 50;

pub const SYS_GETSOCKNAME: u64 = 51;

pub const SYS_GETPEERNAME: u64 = 52;

pub const SYS_SETSOCKOPT: u64 = 54;

pub const SYS_GETSOCKOPT: u64 = 55;

pub const SYS_GETRUSAGE: u64 = 98;

// 地址族
pub const AF_INET: i32 = 2;

pub const AF_INET6: i32 = 10;

// socket 类型
pub const SOCK_STREAM: i32 = 1;

pub const SOCK_DGRAM: i32 = 2;

pub const SOCK_RAW: i32 = 3;

// 协议 (IPPROTO_TCP/UDP 由 edgine-abi 单源提供, 见下方 re-export;
// IPPROTO_RAW 非 sockopt 分派值域, 留本处).
pub const IPPROTO_RAW: i32 = 255;

// Socket ABI 常量 (level + 选项 + 组播成员): 单一权威源 `edgine-abi`,
// Linux x86_64 asm-generic 值域, 与内核 `privileged::net::init::sm_fi`
// 引用同源. 历史漂移 `SO_KEEPALIVE`=8 / `SO_BROADCAST`=32 随单源引用修正为
// 9/6 (plan socket-option-constants-unification 方案 A, 2026-10-19 裁定);
// 内核侧 SO_BROADCAST 为"接受但忽略", SO_KEEPALIVE 已实装 (7200s 缺省).
pub use edgine_abi::socket::{
    IP_ADD_MEMBERSHIP, IP_DROP_MEMBERSHIP, IPPROTO_IP, IPPROTO_IPV6, IPPROTO_TCP, IPPROTO_UDP,
    IPV6_ADD_MEMBERSHIP, IPV6_DROP_MEMBERSHIP, SO_BROADCAST, SO_ERROR, SO_KEEPALIVE, SO_PASSCRED,
    SO_RCVTIMEO, SO_REUSEADDR, SO_REUSEPORT, SO_SNDTIMEO, SO_TYPE, SOL_SOCKET, TCP_NODELAY,
};

/// 网络地址解析私有 syscall 编号与结果结构 — 单一权威源 `edgine-abi` (DNS 双栈 E1).
pub use edgine_abi::net::{EG_AF_INET, EG_AF_INET6, EG_GETADDRINFO, EgAddrInfo};

/// `DHCPv6` 运行时策略配置私有 syscall 编号与结构 — 单一权威源 `edgine-abi` (#298).
pub use edgine_abi::dhcpv6::{EG_DHCPV6_GET_POLICY, EG_DHCPV6_SET_POLICY, EgDhcpv6Policy};

// D8b: poll 事件位 (与内核 `sm_fi.rs` D8b 同值域; poll 族不属 sockopt, 不在
// 本轮 abi 统一范围, 见 plan S1 范围界定).
pub const POLLIN: i16 = 1;

pub const POLLOUT: i16 = 4;

// 标志 (Linux x86_64 / generic ABI 值域, 与内核侧 `MSG_DONTWAIT` /
// `MSG_DONTWAIT_FLAG` 逐字一致 —— 由 host-tests 的 ABI 契约测试锁位).
// `MSG_DONTWAIT` = 0x40 (曾误取 0x80, 会让用户态传该标志而内核视为未知位).
pub const MSG_DONTWAIT: i32 = 0x40;

pub const MSG_PEEK: i32 = 0x02;

// shutdown 方式
pub const SHUT_RD: i32 = 0;

pub const SHUT_WR: i32 = 1;

pub const SHUT_RDWR: i32 = 2;

// ============================================================
// 网络结构体 (POSIX socket ABI)
// ============================================================

// 双栈 (DECISION-032): 用户态 sockaddr 采用 Linux 布局 —— `sa_family_t` 为
// 主机序 (NE) u16, 与内核 `parse_endpoint_trait` 的 `read_unaligned::<u16>`
// 读取契约及 `raw_read_sockaddr_in` 的 `from_ne_bytes` 一致; 端口保持网络序 (BE).
#[repr(C)]
pub struct InAddr {
    pub s_addr: [u8; 4],
}

#[repr(C)]
pub struct SockaddrIn {
    pub sin_family: u16,
    pub sin_port: u16,
    pub sin_addr: InAddr,
    pub sin_zero: [u8; 8],
}

/// `struct ip_mreq` (IPv4 组播成员选项参数, 8 字节): 组地址 + 本地接口地址,
/// 两者均为网络序; `imr_interface` 全零表示"由内核选接口".
///
/// 本内核为单网络接口, 该字段当前被忽略 (见内核 `sm_setsockopt` 的 SIMPLIFIED 注).
#[repr(C)]
pub struct IpMreq {
    pub imr_multiaddr: InAddr,
    pub imr_interface: InAddr,
}

#[repr(C)]
pub struct In6Addr {
    pub s6_addr: [u8; 16],
}

#[repr(C)]
pub struct SockaddrIn6 {
    pub sin6_family: u16,
    pub sin6_port: u16,
    pub sin6_flowinfo: u32,
    pub sin6_addr: In6Addr,
    pub sin6_scope_id: u32,
}

/// `struct ipv6_mreq` (IPv6 组播成员选项参数, 20 字节): 组地址 + 接口索引,
/// 地址为网络序; `ipv6mr_interface` 为 0 表示"由内核选接口".
///
/// 本内核为单网络接口, 该字段当前被忽略 (见内核 `sm_setsockopt` 的 SIMPLIFIED 注).
#[repr(C)]
pub struct Ipv6Mreq {
    pub ipv6mr_multiaddr: In6Addr,
    pub ipv6mr_interface: u32,
}

#[repr(C)]
pub struct Iovec {
    pub iov_base: *mut u8,
    pub iov_len: usize,
}

#[repr(C)]
pub struct Msghdr {
    pub msg_name: *mut u8,
    pub msg_namelen: u32,
    pub msg_iov: *mut Iovec,
    pub msg_iovlen: usize,
    pub msg_control: *mut u8,
    pub msg_controllen: usize,
    pub msg_flags: i32,
}

#[repr(C)]
pub struct RUsage {
    pub ru_utime_sec: i64,
    pub ru_utime_usec: i64,
    pub ru_stime_sec: i64,
    pub ru_stime_usec: i64,
}

// ============================================================
// fcntl — 文件描述符状态标志 (D10: socket fd 的 O_NONBLOCK 经内核落到 per-slot 阻塞标志)
// ============================================================

/// `fcntl` 命令: `F_SETFL` (设置 status flag, Linux/x86 值 4).
pub const F_SETFL: i32 = 4;

/// `O_NONBLOCK` (Linux/x86 `0o4000`): socket fd 经此位请求非阻塞.
pub const O_NONBLOCK: i32 = 0o4000;

// ============================================================
// poll 多路复用 (D8b 接线: 用户态 poll 经内核 Smoltcp 路由取真实 socket revents)
// ============================================================

pub const SYS_POLL: u64 = 7;

/// `struct pollfd` (Linux ABI): fd + 请求事件 + 返回事件, 定长 8 字节.
#[repr(C)]
pub struct PollFd {
    pub fd: i32,
    pub events: i16,
    pub revents: i16,
}

// ============================================================
// select / pselect6 / epoll — 事件等待封装 (LC-0-c/d)
// ============================================================

/// `select` 的 syscall 编号 (canonical x86_64; aarch64 门自动映射).
pub const SYS_SELECT: u64 = 23;

/// `pselect6` 的 syscall 编号.
pub const SYS_PSELECT6: u64 = 270;

/// `epoll_create1` 的 syscall 编号.
pub const SYS_EPOLL_CREATE1: u64 = 291;

/// `epoll_ctl` 的 syscall 编号.
pub const SYS_EPOLL_CTL: u64 = 233;

/// `epoll_wait` 的 syscall 编号.
pub const SYS_EPOLL_WAIT: u64 = 232;

/// `struct timeval` — `select` 超时 (LP64 两个 64 位字段).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Timeval {
    /// 秒
    pub tv_sec: i64,
    /// 微秒 (`< 1_000_000`)
    pub tv_usec: i64,
}

/// 一个 `fd_set` — 1024 位 = 128 字节 (与 `FD_SETSIZE` 同源).
pub type FdSet = [u64; 16];

/// `epoll_ctl` 的 `ADD` 操作码.
pub const EPOLL_CTL_ADD: i32 = 1;

/// `EPOLLIN` 事件位.
pub const EPOLLIN: u32 = 1;

/// `struct epoll_event` — Linux ABI 的 packed 12 字节 (`events@0`, `data@4`).
///
/// 不能用默认 `repr(C)`: 那样是 16 字节, 与外部 musl/glibc 的 12 字节步进
/// 数组错位.
#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct EpollEvent {
    /// 事件掩码
    pub events: u32,
    /// 用户数据 (透传)
    pub data: u64,
}

// ============================================================
// 线程族 wrapper — clone / futex / exit_group / tgkill
// ============================================================

/// 线程入口函数类型: 由 `clone_thread` 在新线程自己的栈上调用.
pub type ThreadEntry = unsafe extern "C" fn(arg: u64);

// ============================================================
// 内存映射 (mmap/munmap — POSIX 编号 9/11, 与内核 dispatch_mm 对齐)
// ============================================================

pub const SYS_MMAP: u64 = 9;

pub const SYS_MUNMAP: u64 = 11;

pub const SYS_MSYNC: u64 = 26;

// msync 标志 (Linux asm-generic 值域)
pub const MS_ASYNC: i32 = 0x01;

pub const MS_INVALIDATE: i32 = 0x02;

pub const MS_SYNC: i32 = 0x04;

// 保护位 (Linux asm-generic 值域, 与内核 functions::mm::mmap 的 prot_to_vma_flags 对齐)
pub const PROT_READ: i32 = 0x1;

pub const PROT_WRITE: i32 = 0x2;

pub const PROT_EXEC: i32 = 0x4;

// 映射标志 (Linux asm-generic 值域)
pub const MAP_SHARED: i32 = 0x01;

pub const MAP_PRIVATE: i32 = 0x02;

pub const MAP_FIXED: i32 = 0x10;

pub const MAP_FIXED_NOREPLACE: i32 = 0x0010_0000;

pub const MAP_ANONYMOUS: i32 = 0x20;

mod fs;
mod io;
mod mem;
mod net;
mod process;
mod system;
mod thread;
mod time;
pub use fs::{
    chmod, close, fchmod, fs_close, fs_mkdir, fs_mount, fs_open, fs_read, fs_readdir, fs_rename,
    fs_rmdir, fs_sync, fs_unlink, fs_unmount, fs_write, fstat_fd, fsync, ftruncate, getrandom,
    link, lseek, lstat_path, open, pread, pwrite, read, readlink, stat_path, symlink, truncate,
    utimensat, write,
};
pub use io::{epoll_create1, epoll_ctl_add, epoll_wait, fcntl, poll, pselect6_read, select_read};
pub use mem::{mmap, msync, munmap};
pub use net::{
    accept, bind, close_socket, connect, dhcpv6_get_policy, dhcpv6_set_policy, getaddrinfo,
    getpeername, getsockname, getsockopt, ioctl, listen, recv, recvfrom, recvmsg, send, sendmsg,
    sendto, setsockopt, shutdown, socket,
};
pub use process::{
    arch_prctl, auth_change_password, auth_create_first, auth_login, auth_logout, dup_fd, dup2_fd,
    fork, geteuid, getpgid, getpid, getuid, kill, pipe_create, proc_exec, proc_exit, proc_get_pwm,
    proc_yield, rt_sigaction, sched_yield, setpgid, setsid, sync, umask, wait_pid,
    wait_pid_options, wait_pid_status, wait_pid_status_nohang,
};
pub use system::{
    ahci_qd_fault, ahci_qd_race, ahci_qd_wake, boot_install, disk_format, disk_info, disk_list,
    disk_partition, egdf_driver, env_chdir, env_chroot, env_getcwd, env_pivot_root, fat_format,
    fb_mmap, fb_open, fb_release, gethostname, hotplug_status, proc_list, reboot, sched_snapshot,
    sethostname, sysinfo,
};
pub use thread::{
    clone_thread, exit_group, futex, futex_wait, futex_wait_bitset, futex_wake, gettid,
    set_tid_address, tgkill, thread_trampoline,
};
pub use time::{clock_gettime, nanosleep, timerfd_create, timerfd_settime};
