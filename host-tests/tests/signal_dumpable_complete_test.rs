//! 信号 siginfo/ucontext/flags/mask/RT 排队与 dumpable 行为回归锁.
//!
//! 以 mock `UserFrame` + 真实用户内存缓冲驱动 `do_signal_deliver`，断言
//! `SA_SIGINFO` 参数、`ucontext` 寄存器、`SA_RESETHAND`、`SA_NODEFER`、
//! `sa_mask`/saved mask 恢复、`SA_ONSTACK`，以及 dumpable 对 `/proc/<pid>`
//! 访问与 `coredump_allowed()` 的门控.

#![cfg(target_arch = "x86_64")]

use std::sync::Mutex;

use edgine::kernel::functions::fs as kfs;
use edgine::kernel::functions::fs::procfs::vfs::PROCFS_FS;
use edgine::kernel::functions::fs::{FileSystem, SubjectId, VfsOpenFlags};
use edgine::kernel::functions::proc::coredump::coredump_allowed;
use edgine::kernel::privileged::proc::Process;
use edgine::kernel::privileged::proc::process::{PROCESS_TABLE, Sigaction};
use edgine::kernel::privileged::proc::scheduler::Scheduler;
use edgine::kernel::privileged::proc::signal::{
    ArchSignalFrame, UserFrame, consume_signal_info, do_signal_deliver, do_signal_queue_info,
    get_sigaction_full, restore_user_signal_frame, set_sigaction_full,
};
use edgine::kernel::privileged::proc::{
    process_get_current_dumpable, process_set_current_dumpable,
};

static GLOBAL: Mutex<()> = Mutex::new(());

const SA_SIGINFO: u64 = 0x0000_0004;
const SA_ONSTACK: u64 = 0x0800_0000;
const SA_NODEFER: u64 = 0x4000_0000;
const SA_RESETHAND: u64 = 0x8000_0000;

struct TestProc {
    pid: u32,
}

impl TestProc {
    fn new(name: &str) -> Self {
        let pid = PROCESS_TABLE
            .allocate_pid()
            .expect("PROCESS_TABLE.allocate_pid 失败");
        let proc = Box::new(Process::new(pid, name, None));
        PROCESS_TABLE.insert(Box::into_raw(proc));
        Scheduler::set_current(pid);
        Self { pid }
    }
}

impl Drop for TestProc {
    fn drop(&mut self) {
        PROCESS_TABLE.remove_and_free(self.pid);
        Scheduler::set_current(0);
    }
}

#[derive(Default)]
struct MockFrame {
    sp: u64,
    pc: u64,
    handler_pc: u64,
    signo: u64,
    siginfo_ptr: u64,
    ucontext_ptr: u64,
    restored_pc: u64,
    restored_sp: u64,
}

impl UserFrame for MockFrame {
    const FRAME_HEADER_SIZE: usize = 8;
    const SP_ALIGN: u64 = 8;

    fn user_sp(&self) -> u64 {
        self.sp
    }

    fn enter_handler(
        &mut self,
        frame_sp: u64,
        _trampoline_addr: u64,
        handler_addr: u64,
        signum: u64,
        siginfo_ptr: u64,
        ucontext_ptr: u64,
    ) {
        self.sp = frame_sp;
        self.handler_pc = handler_addr;
        self.signo = signum;
        self.siginfo_ptr = siginfo_ptr;
        self.ucontext_ptr = ucontext_ptr;
    }

    fn snapshot(&self, sig: u8) -> ArchSignalFrame {
        // SAFETY: ArchSignalFrame 为纯整数 POD 结构, 全零是合法初值, 随后填关键寄存器.
        let mut sf: ArchSignalFrame = unsafe { core::mem::zeroed() };
        sf.rip = self.pc;
        sf.rsp = self.sp;
        sf.signum = u64::from(sig);
        sf
    }

    fn restore(&mut self, sf: &ArchSignalFrame) {
        self.restored_pc = sf.rip;
        self.restored_sp = sf.rsp;
    }
}

fn raw_siginfo(sig: u8, code: i32, marker: u32) -> [u8; 128] {
    let mut raw = [0u8; 128];
    raw[0..4].copy_from_slice(&i32::from(sig).to_le_bytes());
    raw[4..8].copy_from_slice(&0i32.to_le_bytes());
    raw[8..12].copy_from_slice(&code.to_le_bytes());
    raw[12..16].copy_from_slice(&marker.to_le_bytes());
    raw
}

fn read_u32(addr: u64) -> u32 {
    let mut b = [0u8; 4];
    for (i, slot) in b.iter_mut().enumerate() {
        // SAFETY: 调用方保证 addr 指向 LowMem 低地址有效字节区间且测试串行.
        *slot = unsafe { core::ptr::read_unaligned((addr + i as u64) as *const u8) };
    }
    u32::from_le_bytes(b)
}

fn read_u64(addr: u64) -> u64 {
    let mut b = [0u8; 8];
    for (i, slot) in b.iter_mut().enumerate() {
        // SAFETY: 调用方保证 addr 指向 LowMem 低地址有效字节区间且测试串行.
        *slot = unsafe { core::ptr::read_unaligned((addr + i as u64) as *const u8) };
    }
    u64::from_le_bytes(b)
}

struct LowMem {
    ptr: *mut u8,
    len: usize,
}

impl LowMem {
    fn new(len: usize) -> Self {
        // SAFETY: mmap 声明与 Linux libc ABI 一致, host 测试进程已链接 libc.
        unsafe extern "C" {
            fn mmap(
                addr: *mut core::ffi::c_void,
                len: usize,
                prot: i32,
                flags: i32,
                fd: i32,
                offset: i64,
            ) -> *mut core::ffi::c_void;
        }
        // MAP_PRIVATE(2) | MAP_ANONYMOUS(0x20) | MAP_32BIT(0x40): 保证地址
        // 落在 USER_ADDR_MAX 以下, 使 copy_to_user 路径按真实用户指针校验通过.
        // SAFETY: 匿名私有映射参数合法; 返回地址随后检查空值/失败值.
        let p = unsafe { mmap(core::ptr::null_mut(), len, 1 | 2, 2 | 0x20 | 0x40, -1, 0) };
        assert!(!p.is_null() && p as isize != -1, "mmap 失败");
        Self {
            ptr: p.cast::<u8>(),
            len,
        }
    }

    fn base(&self) -> u64 {
        self.ptr as u64
    }

    fn top16(&self) -> u64 {
        (self.base() + self.len as u64) & !0xF
    }
}

impl Drop for LowMem {
    fn drop(&mut self) {
        // SAFETY: munmap 声明与 Linux libc ABI 一致, host 测试进程已链接 libc.
        unsafe extern "C" {
            fn munmap(addr: *mut core::ffi::c_void, len: usize) -> i32;
        }
        // SAFETY: self.ptr/self.len 来自本对象 LowMem::new 的 mmap 映射, 且未重复释放.
        unsafe {
            munmap(self.ptr.cast::<core::ffi::c_void>(), self.len);
        }
    }
}

fn proc_ptr(pid: u32) -> *mut Process {
    PROCESS_TABLE.get(pid).expect("进程必须存在")
}

fn proc_ref(pid: u32) -> &'static Process {
    // SAFETY: pid 来自 TestProc 持有的进程表槽位, 测试由 GLOBAL 串行且引用期间不释放.
    unsafe { &*proc_ptr(pid) }
}

fn proc_mut(pid: u32) -> &'static mut Process {
    // SAFETY: 同 proc_ref; 测试串行保证此刻不存在其它活跃引用.
    unsafe { &mut *proc_ptr(pid) }
}

#[test]
fn siginfo_ucontext_flags_mask_and_restore() {
    let _guard = GLOBAL.lock().expect("全局锁");
    let tp = TestProc::new("signal-complete");
    let pid = tp.pid;

    // 16 KiB 模拟用户栈（MAP_32BIT 低地址）, 16 字节对齐顶部.
    let stack = LowMem::new(16 * 1024);
    let base = stack.base();
    let top = stack.top16();
    let orig_pc = 0x0040_1234_5678u64;
    let orig_sp = top - 0x100;
    let handler = 0x0040_9999_0000u64;

    let mask_extra = 1u64 << (12 - 1); // SIGUSR2
    let saved_blocked = 1u64 << (13 - 1); // SIGPIPE
    {
        let p = proc_mut(pid);
        p.blocked_mask
            .store(saved_blocked, core::sync::atomic::Ordering::Release);
    }
    let action = Sigaction {
        handler,
        flags: SA_SIGINFO | SA_RESETHAND,
        restorer: 0,
        mask: mask_extra,
    };
    assert!(set_sigaction_full(pid, 10, action).is_some());

    let mut rawinfo = raw_siginfo(10, 0x1234_5678, 0xAABB_CCDD);
    rawinfo[16..20].copy_from_slice(&77i32.to_le_bytes());
    do_signal_queue_info(pid, 10, rawinfo).expect("入队 SIGUSR1 应成功");

    let mut frame = MockFrame {
        sp: orig_sp,
        pc: orig_pc,
        ..Default::default()
    };
    let _ = do_signal_deliver(&mut frame);
    assert_eq!(frame.handler_pc, handler, "PC 应切到 handler");
    assert_eq!(frame.signo, 10, "第一参数 signum=10");
    assert!(frame.siginfo_ptr >= base && frame.siginfo_ptr < base + stack.len as u64);
    assert!(frame.ucontext_ptr > frame.siginfo_ptr);
    assert_eq!(read_u32(frame.siginfo_ptr), 10, "siginfo.si_signo");
    assert_eq!(
        read_u32(frame.siginfo_ptr + 8),
        0x1234_5678,
        "siginfo.si_code"
    );
    assert_eq!(
        read_u32(frame.siginfo_ptr + 12),
        0xAABB_CCDD,
        "raw 负载透传"
    );

    // x86_64 glibc ucontext: mcontext.gregs[REG_RIP=16] 位于 40+16*8=168.
    assert_eq!(
        read_u64(frame.ucontext_ptr + 168),
        orig_pc,
        "ucontext 保存 RIP"
    );
    assert_eq!(
        read_u64(frame.ucontext_ptr + 160),
        orig_sp,
        "ucontext 保存 RSP"
    );

    // SA_RESETHAND: 进入 handler 后动作已重置为 SIG_DFL.
    assert_eq!(
        get_sigaction_full(pid, 10).expect("表项存在").handler,
        0,
        "SA_RESETHAND 应把 handler 重置为 SIG_DFL"
    );

    let blocked = proc_ref(pid)
        .blocked_mask
        .load(core::sync::atomic::Ordering::Acquire);
    let sig_bit = 1u64 << (10 - 1);
    assert_ne!(blocked & saved_blocked, 0, "原阻塞位保留");
    assert_ne!(blocked & mask_extra, 0, "sa_mask 额外阻塞位生效");
    assert_ne!(blocked & sig_bit, 0, "默认自动阻塞当前信号");
    assert_eq!(
        blocked & !(saved_blocked | mask_extra | sig_bit),
        0,
        "不得产生多余阻塞位"
    );

    // 模拟 handler ret 后 rsp 指向 SignalFrame 起点 (帧头 8 字节已弹出).
    let mut ret_frame = MockFrame {
        sp: frame.sp + 8,
        ..Default::default()
    };
    assert!(
        restore_user_signal_frame(&mut ret_frame),
        "sigreturn 应恢复"
    );
    assert_eq!(ret_frame.restored_pc, orig_pc, "恢复原 RIP");
    assert_eq!(ret_frame.restored_sp, orig_sp, "恢复原 RSP");
    let after = proc_ref(pid)
        .blocked_mask
        .load(core::sync::atomic::Ordering::Acquire);
    assert_eq!(
        after, saved_blocked,
        "sigreturn 恢复进入 handler 前的阻塞掩码"
    );
}

#[test]
fn sa_nodefer_and_sa_onstack() {
    let _guard = GLOBAL.lock().expect("全局锁");
    let tp = TestProc::new("signal-nodefer");
    let pid = tp.pid;
    let stack = LowMem::new(16 * 1024);
    let top = stack.top16();
    let handler = 0x0040_8888_0000u64;
    let saved = 1u64 << (13 - 1);
    let extra = 1u64 << (12 - 1);
    proc_mut(pid)
        .blocked_mask
        .store(saved, core::sync::atomic::Ordering::Release);
    set_sigaction_full(
        pid,
        10,
        Sigaction {
            handler,
            flags: SA_NODEFER | SA_SIGINFO,
            restorer: 0,
            mask: extra,
        },
    );
    do_signal_queue_info(pid, 10, raw_siginfo(10, 0, 1)).unwrap();
    let mut f = MockFrame {
        sp: top - 0x200,
        pc: 0x1234,
        ..Default::default()
    };
    let _ = do_signal_deliver(&mut f);
    assert_eq!(f.handler_pc, handler);
    let blocked = proc_ref(pid)
        .blocked_mask
        .load(core::sync::atomic::Ordering::Acquire);
    assert_eq!(blocked & saved, saved);
    assert_eq!(blocked & extra, extra);
    assert_eq!(blocked & (1u64 << (10 - 1)), 0, "SA_NODEFER 不阻塞当前信号");

    // 独立进程验证 SA_ONSTACK: handler 帧必须落在替代栈范围.
    drop(tp);
    let tp2 = TestProc::new("signal-onstack");
    let pid2 = tp2.pid;
    let alt = LowMem::new(16 * 1024);
    let alt_base = alt.base();
    {
        let p = proc_ref(pid2);
        p.sigaltstack_addr
            .store(alt_base, core::sync::atomic::Ordering::Release);
        p.sigaltstack_size
            .store(alt.len as u64, core::sync::atomic::Ordering::Release);
        p.sigaltstack_flags
            .store(0, core::sync::atomic::Ordering::Release);
    }
    set_sigaction_full(
        pid2,
        10,
        Sigaction {
            handler,
            flags: SA_ONSTACK | SA_SIGINFO,
            restorer: 0,
            mask: 0,
        },
    );
    do_signal_queue_info(pid2, 10, raw_siginfo(10, 0, 2)).unwrap();
    let main_stack = LowMem::new(16 * 1024);
    let main_top = main_stack.top16();
    let mut f2 = MockFrame {
        sp: main_top - 0x200,
        pc: 0x1234,
        ..Default::default()
    };
    let _ = do_signal_deliver(&mut f2);
    assert_eq!(f2.handler_pc, handler);
    assert!(
        f2.sp >= alt_base && f2.sp < alt_base + alt.len as u64,
        "SA_ONSTACK handler 帧必须位于替代栈"
    );
    assert_ne!(
        proc_ref(pid2)
            .sigaltstack_flags
            .load(core::sync::atomic::Ordering::Acquire)
            & 1,
        0,
        "进入替代栈 handler 后置 SS_ONSTACK"
    );
}

#[test]
fn rt_fifo_and_standard_merge() {
    let _guard = GLOBAL.lock().expect("全局锁");
    let tp = TestProc::new("signal-queue");
    let pid = tp.pid;
    // 标准信号重复入队只保留最早负载并清 pending.
    do_signal_queue_info(pid, 10, raw_siginfo(10, 0, 1)).unwrap();
    do_signal_queue_info(pid, 10, raw_siginfo(10, 0, 2)).unwrap();
    {
        let p = proc_ref(pid);
        assert_eq!(p.pending_siginfo.lock().len(), 1, "标准信号应合并");
        let first = consume_signal_info(p, 10);
        assert_eq!(
            read_u32(core::ptr::addr_of!(first) as u64 + 12),
            1,
            "保留最早负载"
        );
        assert_eq!(
            p.signal_pending_get() & (1u64 << (10 - 1)),
            0,
            "消费后 pending 位清除"
        );
    }
    // 实时信号每次入队 FIFO; 队列未空时 pending 位保持.
    for marker in 1..=3 {
        do_signal_queue_info(pid, 40, raw_siginfo(40, 0, marker)).unwrap();
    }
    {
        let p = proc_ref(pid);
        assert_eq!(p.pending_siginfo.lock().len(), 3, "RT 信号逐条排队");
        let bit = 1u64 << (40 - 1);
        for marker in 1..=3 {
            let raw = consume_signal_info(p, 40);
            assert_eq!(
                read_u32(core::ptr::addr_of!(raw) as u64 + 12),
                marker,
                "RT 信号按 FIFO 消费"
            );
            if marker < 3 {
                assert_ne!(p.signal_pending_get() & bit, 0, "仍有条目时保持 pending");
            } else {
                assert_eq!(p.signal_pending_get() & bit, 0, "最后一条消费后清 pending");
            }
        }
    }
}

#[test]
fn dumpable_gates_procfs_and_coredump() {
    let _guard = GLOBAL.lock().expect("全局锁");
    let tp = TestProc::new("dumpable-complete");
    let pid = tp.pid;
    proc_mut(pid).set_pwm(1000);

    // 默认 dumpable=1: 同主体可打开 /proc/<pid>/status, coredump_allowed 为真.
    assert_eq!(process_get_current_dumpable(), 1);
    assert!(
        coredump_allowed(),
        "默认 RLIMIT_CORE=∞ 且 dumpable=1 应允许 core"
    );
    PROCFS_FS.fs_init().expect("procfs init");
    PROCFS_FS.fs_mount("proc").expect("procfs mount");
    let path = format!("{pid}/status");
    let rdonly = VfsOpenFlags::RDONLY.bits();
    assert!(
        PROCFS_FS
            .fs_open(&path, rdonly, SubjectId::new(1000))
            .is_ok(),
        "dumpable=1 时同主体应可访问 /proc/<pid>/status"
    );
    assert!(
        PROCFS_FS
            .fs_open(&path, rdonly, SubjectId::new(2000))
            .is_err(),
        "异主体访问应拒绝"
    );

    // dumpable=0: 同主体 /proc 访问与 core 采集都关闭.
    assert!(process_set_current_dumpable(0));
    assert_eq!(process_get_current_dumpable(), 0);
    assert!(!coredump_allowed(), "dumpable=0 时不得允许 core");
    assert!(
        PROCFS_FS
            .fs_open(&path, rdonly, SubjectId::new(1000))
            .is_err(),
        "dumpable=0 时同主体也不得读取 /proc/<pid>/status"
    );
    // 重新打开后恢复.
    assert!(process_set_current_dumpable(1));
    assert!(coredump_allowed());
    assert!(
        PROCFS_FS
            .fs_open(&path, rdonly, SubjectId::new(1000))
            .is_ok()
    );
    let _ = kfs::init;
}
