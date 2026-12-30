//! Edgine Init-Test — 用户态启动期探针载体 (`print_char`)
//!
//! 只在 `SELFTEST_PAYLOAD=1` 的测试载荷中作为 `opt/edgine-test/bin/init-test` 交付; 内核按
//! `rdinit=/opt/edgine-test/bin/init-test` 直接把它装成 PID 1, 生产 `/init` 不参与.

#![no_std]
#![no_main]
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicI32, AtomicI64, AtomicU32, AtomicU64, Ordering};
use userlib::sys::{
    AF_INET, ARCH_GET_FS, ARCH_SET_FS, CLOCK_MONOTONIC, CLONE_CHILD_CLEARTID, CLONE_CHILD_SETTID,
    CLONE_FILES, CLONE_FS, CLONE_PARENT_SETTID, CLONE_SETTLS, CLONE_SIGHAND, CLONE_THREAD,
    CLONE_VM, EAGAIN, IPPROTO_TCP, InAddr, Itimerspec, MAP_SHARED, MS_SYNC, O_CREAT, O_RDONLY,
    O_RDWR, O_TRUNC, O_WRONLY, POLLIN, PROT_READ, PROT_WRITE, PollFd, Rseq, SHUT_WR, SO_REUSEADDR,
    SOCK_STREAM, SOL_SOCKET, SockaddrIn, TCP_NODELAY, TFD_NONBLOCK, Timespec, UserDirEntry, accept,
    ahci_qd_fault, ahci_qd_race, ahci_qd_wake, arch_prctl, bind, clock_gettime, clone_thread,
    close_socket, dup2_fd, env_chdir, env_chroot, exit_group, fork, fs_close, fs_mkdir, fs_open,
    fs_read, fs_readdir, fs_unlink, fs_write, ftruncate, futex_wait, futex_wait_bitset, futex_wake,
    getpid, getsockopt, gettid, kill, listen, lseek, mmap, msync, munmap, nanosleep, pipe_create,
    poll, proc_exec, proc_exit, readlink, recv, rseq, rt_sigaction, sched_snapshot, sched_yield,
    send, set_tid_address, setsockopt, shutdown, socket, tgkill, timerfd_create, timerfd_settime,
    wait_pid, wait_pid_status, wait_pid_status_nohang,
};
// LC-0-d: 事件等待 `[COMPAT]` 探针用的 select/pselect6/epoll 封装.
use userlib::sys::{
    EPOLLIN, EpollEvent, FdSet, Timeval, epoll_create1, epoll_ctl_add, epoll_wait, pselect6_read,
    select_read,
};
// 仅 x86_64 探针用到的匿名映射标志; aarch64 无 MM-01 e2e 腿, 分列以免未用导入告警.
#[cfg(target_arch = "x86_64")]
use userlib::sys::{MAP_ANONYMOUS, MAP_PRIVATE};
// 匿名共享帧计数探针是 x86_64 专属; 其余架构导入即 unused, 故按架构分列.
#[cfg(target_arch = "x86_64")]
use userlib::sys::{SysInfo, sysinfo};
// 进程组读写只被 C2a 作业控制探针用, 而该探针是 x86_64 专属 ⇒ 按架构分列.
#[cfg(target_arch = "x86_64")]
use userlib::sys::ioctl;
#[cfg(target_arch = "x86_64")]
use userlib::sys::{getpgid, setpgid, setsid, wait_pid_options};
// 仅 x86_64 探针 (ipv6_udp_probe / udp_connect_probe / mcast_probe / udp_echo_probe) 用到的
// UDP 与组播成员管理 ABI; aarch64 无对应 NIC/RA/注帧环境, 故按架构分列以免未用导入告警.
#[cfg(target_arch = "x86_64")]
use userlib::sys::{
    AF_INET6, EG_AF_INET6, EgAddrInfo, F_SETFL, IP_ADD_MEMBERSHIP, IP_DROP_MEMBERSHIP, IPPROTO_IP,
    IPPROTO_IPV6, IPPROTO_UDP, IPV6_ADD_MEMBERSHIP, IPV6_DROP_MEMBERSHIP, In6Addr, IpMreq,
    Ipv6Mreq, O_NONBLOCK, SOCK_DGRAM, SockaddrIn6, connect, fcntl, getaddrinfo, getpeername,
    getsockname, recvfrom, sendto,
};
use userlib::{line, print, print_char, print_dec, println};
// 生产/测试共用的启动原语 (根切换、/dev 挂载、标准流、休眠与终态回收).
use init_common::{delay_ms, dev_mount, file_present, idle_reap, install_stdio, proc_mount};
// DHCPv6 运行时策略配置面 (#298): 纯配置 syscall, 不依赖网络/NIC, 双架构通用.
use userlib::sys::{EgDhcpv6Policy, dhcpv6_get_policy, dhcpv6_set_policy};

// EGDF 用户态驱动 E2E 探针（仅 x86_64 + egdf-testdev feature 构建时有节点）.
#[cfg(target_arch = "x86_64")]
use userlib::sys::{
    EGDF_DRIVER_BIND, EGDF_DRIVER_COUNT, EGDF_DRIVER_INFO, EGDF_DRIVER_IRQ_ACK, EGDF_DRIVER_MAP,
    EGDF_DRIVER_NODE_AT, EGDF_DRIVER_UNBIND, EGDF_DRIVER_UNMAP, EGDF_INFO_FLAG_BOUND,
    EGDF_INFO_FLAG_CAPABLE, EGDF_INFO_FLAG_IRQ_MASKED, EGDF_INFO_FLAG_MAPPED, EgdfDriverInfo,
    egdf_driver,
};

/// EGDF 用户态驱动 IRQ 通知信号（与内核 `EGDF_IRQ_SIGNAL` 一致）.
#[cfg(target_arch = "x86_64")]
const EGDF_IRQ_SIGNAL: i32 = 10;
/// 单次 IRQ 等待上限；真实 IRQ 路径不应接近该值.
#[cfg(target_arch = "x86_64")]
const EGDF_IRQ_TIMEOUT_MS: u64 = 3_000;
/// 测试探针的 QEMU edu MMIO 窗口.
#[cfg(target_arch = "x86_64")]
const EGDF_TEST_MMIO_SIZE: u64 = 4_096;
/// 已收到的 EGDF IRQ 信号次数.
#[cfg(target_arch = "x86_64")]
static EGDF_IRQ_HITS: AtomicU32 = AtomicU32::new(0);

#[cfg(target_arch = "x86_64")]
mod bench;
mod bpf_probe;

/// KPTI-09 探针目标: 内核镜像基址的**高半区(高别名)映射**。
///
/// 该地址在任何用户视图下都不得可读 —— 读到值即 KPTI 隔离失效。
/// 基址取自各架构链接脚本把内核镜像放在物理 LMA 起点的约定：
/// - `x86_64`: `KERNEL_BASE(0xFFFF_8000_0000_0000) + 0x100000`
///   （见 `privileged/link/x86_64.ld` 的 `. = 0x100000`，对应
///   `privileged/mm/mod.rs` 的 `KERNEL_BASE`）。
/// - aarch64: `KERNEL_BASE(0xFFFF_0000_0000_0000) + 0x4008_0000`
///   （见 `privileged/link/aarch64.ld` 的 `. = 0x40080000`，对应
///   `privileged/mm/mod.rs` 的 `KERNEL_BASE`）。
#[cfg(target_arch = "x86_64")]
const KERNEL_IMAGE_ALIAS: u64 = 0xFFFF_8000_0000_0000 + 0x10_0000;
#[cfg(target_arch = "aarch64")]
const KERNEL_IMAGE_ALIAS: u64 = 0xFFFF_0000_0000_0000 + 0x4008_0000;

/// 探针门控: 仅当全局自测标记存在时执行 `$body`.
///
/// 标记由引导根 `/opt/edgine-test/share/selftest` 承载, 只由测试打包注入
/// (`make_initramfs_cpio.py --selftest-payload`); 默认打包不带 ⇒ 生产启动不跑
/// 任何探针. 用宏而非 `if`
/// 包裹, 是为了让启动序列四百行的缩进与探针本体的可读性保持不变.
macro_rules! probe_if_selftest {
    ($enabled:expr, $($body:tt)*) => {
        if $enabled {
            $($body)*
        }
    };
}

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    proc_exit(1);
}

/// init 入口: 依次跑 IPC / KPTI / 网络探针 (仅自测载荷), 最后进入阻塞回收.
///
/// # Panics
///
/// `fork` 返回的 pid 超出 `i32` 时 panic —— 正常路径下 pid 恒为小正整数.
#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    print_char(b'X');
    print_char(b'\n');
    // G6 丙: 全局自测标记, 从当前最终根 (EGFS 直根或 ramfs) 读取.
    let selftest = file_present(b"/opt/edgine-test/share/selftest\0");
    // ── P8: msync 端到端 (落在当前最终根: EGFS 直根或 ramfs) ───────────────
    // 覆盖真实用户态 mmap(MAP_SHARED) → 写入 → msync → munmap/close → 重开读回;
    // 另用 5 字节短文件验证末页写回按 stat.size 截断, 不把文件扩到整页.
    probe_if_selftest!(selftest, msync_probe(););
    // EGDF 用户态驱动 E2E（仅 x86_64；普通构建下无 capable 节点则打印 SKIP）.
    probe_if_selftest!(selftest, egdf_user_driver_probe(););
    // MM-01 匿名共享 e2e: 父写 → fork → 子读可见 → 子写 → 父读可见;
    // 同时用 MAP_PRIVATE 负测试锁 COW 隔离. 探针跑在引导根/直根上, 不依赖盘上文件.
    #[cfg(target_arch = "x86_64")]
    probe_if_selftest!(selftest, anon_shared_probe(););
    // P1: 真实用户态 tty/VT_ACTIVATE 探针标记。标记只在 qemu_vt_test.sh 重打
    // cpio 时注入，且只存在于引导根；切根后 `/bin` 指向磁盘根，故必须在切根前
    // 取标记，探针本体放到 `dev_mount()` 之后跑（那时 `/dev` 已由生产路径挂好）。
    #[cfg(target_arch = "x86_64")]
    let vt_probe_enabled = file_present(b"/opt/edgine-test/share/vt-ioctl\0");
    // 生产启动: 在最终根把 DevFS 挂到 `/dev`, 此后 `/dev/tty` 等标准设备节点
    // 对所有用户进程可达 (不再依赖测试载荷自挂).
    dev_mount();
    // PF-5: 生产 `/proc` 挂载 (在 `/dev` 之后、用户探针之前).
    proc_mount();
    // 档 B: 标准流装成真实 fd (0/1/2 → open("/dev/console")), 此后读写都走
    // VFS 的 DevFS 对象, 不再依赖 syscall 层的 fd 0/1/2 旁路.
    install_stdio();
    // PF-5: `/proc` 用户态 e2e —— 目录枚举、静态文本、进程条目与只读负控制.
    // 挂载本身由上面的生产 `proc_mount()` 完成，探针不再自挂.
    procfs_probe();
    // 档 B: 键盘 → active VT 输入环 → read(0) 的端到端探针 (仅测试载荷).
    #[cfg(target_arch = "x86_64")]
    probe_if_selftest!(selftest, kbd_read_probe(file_present(b"/opt/edgine-test/share/kbd-in\0")););
    // C2a: tty 作业控制 (前台进程组 / SIGTTIN / SIGTTOU) 端到端探针.
    #[cfg(target_arch = "x86_64")]
    probe_if_selftest!(selftest, jc_probe(file_present(b"/opt/edgine-test/share/jc\0")););
    // C2b1: 真停止态 + WUNTRACED/WCONTINUED 端到端探针 (自带 /proc 挂载).
    #[cfg(target_arch = "x86_64")]
    probe_if_selftest!(selftest, js_probe(file_present(b"/opt/edgine-test/share/js\0")););
    // C2b2: 会话↔终端绑定 (TIOCSCTTY) + SIG_IGN 放行端到端探针.
    #[cfg(target_arch = "x86_64")]
    probe_if_selftest!(selftest, ct_probe(file_present(b"/opt/edgine-test/share/ct\0")););
    // P1 真实用户态 tty 探针: 依赖上面 dev_mount() 生产出的 `/dev`, 自身不再挂载.
    #[cfg(target_arch = "x86_64")]
    probe_if_selftest!(selftest, vt_user_probe(vt_probe_enabled););
    // GFX-1 evdev 探针: /dev/input/event0(键盘) + event1(鼠标) 的 ioctl/read/poll 全链路.
    #[cfg(target_arch = "x86_64")]
    probe_if_selftest!(selftest, evdev_probe(file_present(b"/opt/edgine-test/share/input-evdev\0")););
    // GFX-1 aarch64: virtio-input 键盘全链路探针 (与 x86 共用 input-evdev 标记).
    #[cfg(target_arch = "aarch64")]
    probe_if_selftest!(selftest, virtio_evdev_probe(file_present(b"/opt/edgine-test/share/input-evdev\0")););
    // GFX-2 DRM/KMS legacy 探针: /dev/dri/card0 全链路 (双架构 simpledrm).
    probe_if_selftest!(selftest, drm_probe(file_present(b"/opt/edgine-test/share/gfx-drm\0")););
    // GFX-4 共享缓冲: UDS SCM_RIGHTS 跨进程传 memfd + ftruncate + mmap(MAP_SHARED).
    probe_if_selftest!(selftest, gfx4_shm_probe(file_present(b"/opt/edgine-test/share/gfx-shm\0")););
    // GFX-5 最小 UAPI 探针: 独立测试二进制 gfx-probe (DRM 薄封装 + 输入/VT/owner/panic).
    probe_if_selftest!(selftest, gfx_uapi_probe(file_present(b"/opt/edgine-test/share/gfx-uapi\0")););
    // BPF-7 全链路探针: map 创建/更新/查询、验证失败日志、带日志加载、执行与 fd 回收.
    probe_if_selftest!(selftest, bpf_probe::run(file_present(b"/opt/edgine-test/share/bpf-probe\0")););
    // IPC 机制探针: 覆盖 `kernel_init` 的 `ipc_init()` 接线 (未接线时首次
    // `pipe()` 会按 0..IPC_MAX_PIPES 索引空 Vec 而越界 panic). 须在 fork 前
    // 同步完成, 避免与 echo 子进程的 fd 分配交错.
    probe_if_selftest!(selftest, pipe_probe(););
    // timerfd 阻塞 read e2e: 真 syscall 路径走 wait_for_ticks → 调度器阻塞 →
    // hrtimer 回调唤醒; host 单测覆盖队列语义, 此处覆盖真实睡眠与唤醒.
    probe_if_selftest!(selftest, timerfd_probe(););
    // uaccess 只读指针回归: clone 的 TID 回写目标若在 .text 只读页, 必须返回 EFAULT,
    // 不能把核态写保护故障升级成 panic/停机 (UEFI CR0.WP=1 下的 U-1 根因回归锁).
    probe_if_selftest!(selftest, uaccess_probe(););
    // LC-0-d: 事件等待语义 `[COMPAT]` 端到端腿 (双架构同一入口).
    probe_if_selftest!(selftest, compat_probe(););
    // 第一次 fork：子进程立即退出，父进程 wait4 收割 —— 收割路径 `remove_and_free`
    // 使 `Process::drop` 运行并销毁其地址空间 (走 destroy_page_table)，该批待释放帧
    // 必然滞留 pending 链（远程核尚未追平代），父进程继续执行
    vm_lifecycle_probes(selftest);

    // ── B-04.2: 用户进程块完成唤醒探针 ────────────────────────────────
    // 载荷只在 `x86_64_ahci_qd_boot_test.sh wake` 的 cpio 中出现；普通启动腿
    // 直接跳过。放在 KPTI 探针之后，保证子进程 pid > AHCI_BOOT_POLL_PID_MAX，
    // 走 `process_block_prepare` 睡眠等待而非启动期轮询。
    probe_if_selftest!(selftest, ahci_wake_probe(););
    #[cfg(target_arch = "x86_64")]
    probe_if_selftest!(selftest, bench::run(););

    // ── K-00: 用户态 TLS 基址随切换恢复 ─────────────────────────────────
    // 必须在 busy 忙等子进程 fork 之前同步完成: 本探针依赖父子进程交替让出
    // CPU 观察切换恢复, 忙等子进程独占次核会降低交替机会.
    probe_if_selftest!(selftest, tls_probe(););
    probe_if_selftest!(selftest, lc3_rseq_probe(););

    // ── K-07a: 线程组运行时探针 ────────────────────────────────────────
    // 同样必须在 busy 忙等子进程 fork 之前同步完成: 线程腿依赖"父线程睡下 →
    // 子线程上核 → 子线程睡下 → 父线程上核"的交替推进, 忙等子进程独占一个核
    // 会拖慢该交替直至撞上重试上界.
    probe_if_selftest!(selftest, thread_probe(););

    // ── D7 S1: set_tid_address 退出清理集成腿 ───────────────────────────
    // 线程组仍存活时, 线程经 set_tid_address 登记的用户字必须在退出时清零并
    // 唤醒等待者; 登记只读 .text 时必须静默跳过, 不能在退出路径触发内核 #PF.
    probe_if_selftest!(selftest, tidclear_probe(););

    // ── A-10: 返回用户态信号投递探针 ────────────────────────────────────
    // 必须在 busy 忙等子进程 fork 之前同步完成: IRQ 腿依赖目标线程在次核上
    // 纯用户自旋, 忙等子进程会抢占该核并掩盖定时器中断的投递窗口.
    probe_if_selftest!(selftest, sig_probe(););

    // ── K-07b 批2: execve 运行时探针 ────────────────────────────────────
    // 载荷 `/opt/edgine-test/bin/exectest` 只来自 boot-module cpio; 载体缺失时自检打印 SKIP
    // (A-14 三态), 载荷在而腿失败才打印 FAIL, 与网络探针"无宿主服务即 FAIL
    // 并继续"同口径.
    // 必须在 busy 忙等子进程 fork 之前同步完成: 探针靠父进程 wait4 收割.
    probe_if_selftest!(selftest, exec_probe(););
    probe_if_selftest!(selftest, dyn_probe(););
    // LC-1-a: 真实 musl 动态 pthread 探针 (create/join/TLS/mutex/detach/栈边界).
    // 放在 dyn_probe 之后, 与 D5/D6 共用同一套 musl loader/libc 载体.
    probe_if_selftest!(selftest, musl_pthread_probe(););
    // LC-1-b: 真实 musl 动态 dlopen 探针 (单级 .so/符号查找/缺失符号/重装载).
    probe_if_selftest!(selftest, musl_dlopen_probe(););
    // LC-1-d: musl 多级 NEEDED 链与 LD_LIBRARY_PATH 覆盖.
    probe_if_selftest!(selftest, musl_chain_probe(););
    // LC-1-c: 真实 busybox 七类 applet + 独立 Lua 解释器组合路径.
    probe_if_selftest!(selftest, lc1c_applet_probe(););
    probe_if_selftest!(selftest, dyn_negative_probe(););
    probe_if_selftest!(selftest, dyn_badfmt_probe(););
    probe_if_selftest!(selftest, glibc_probe(););
    // LC-2-d: glibc 默认路径/libm+libz/多级 NEEDED/RUNPATH/RPATH/cache 搜索链.
    probe_if_selftest!(selftest, glibc_search_probe(););
    // LC-2-a: 静态 glibc 探针（不经 loader；TLS/brk/stdio/getrandom）.
    probe_if_selftest!(selftest, glibc_static_probe(););

    // ── W-7/P4: 进程级 wasm 载体探针 ─────────────────────────────────────
    // cpio 载荷 `/opt/edgine-test/share/hello.wasm` → fork → execve 该路径 (命中 `\0asm` 分派,
    // 装载用户态 wasmi 运行时 /bin/wasmrun, 由其解释执行) → 父进程按
    // wstatus == 0 判定 (模块 `_start` 正常返回). 载体缺失时自检打印 SKIP;
    // 失败打印 `[WASM] FAIL` 并继续.
    probe_if_selftest!(selftest, wasm_probe(););

    // ── P1: 用户态 wasmi stdio demo 探针 ─────────────────────────────────
    // wasi-sdk 真产物 hello_wasi.wasm (最小 WASI: fd_write + proc_exit) → fork →
    // execve (命中 `\0asm` 分派). 内核装载用户态 wasmi 运行时 wasmrun, stdio
    // 输出 "hello from wasmi" 且退出码 0. 事实报告退出码 (不判 PASS/FAIL),
    // 由专项 QEMU 腿消费.
    probe_if_selftest!(selftest, wasmi_probe(););

    // ── P3: WASI 覆盖探针 ───────────────────────────────────────────────
    // wasi-sdk 真产物 wasi_p3.wasm → fork → execve. 专打 P2 未在真机载荷覆盖
    // 的 fd_allocate/fd_advise/fd_renumber/fd_dup/path_filestat_set_times/
    // fd_prestat_* 与错误分支. 事实报告 `[WASMI-P3] exit=N`, 由
    // scripts/wasmi_wasi_test.sh 消费 `P3 done fails=0` + exit=0.
    probe_if_selftest!(selftest, wasi_p3_probe(););

    // LC-2-c: 发行版 coreutils 子集 + bash -c + python3 -c 真实程序组合.
    // 必须排在 wasm/wasmi 专项探针之后：`wasmi_boot_test.sh` 与
    // `wasmi_wasi_test.sh` 的默认 90s 门禁只等本组 wasm 里程碑，而本探针
    // 在 x86_64 TCG 上运行 Python 需十余秒，排在前面会把专项门禁拖到超时；
    // 同时也仍须在 runtime_probes 的忙等子进程 fork 之前同步完成.
    probe_if_selftest!(selftest, lc2c_real_probe(););

    // ── #108 丙: aarch64 缺页 / COW 恢复路径真链探针 ─────────────────────
    // 必须在 busy 忙等子进程 fork 之前同步完成: 三腿都靠父进程 wait4 收割子进程,
    // 且 `reuse` 腿要求子进程页表**已拆除** (持有计数回到 1) 才成立.
    #[cfg(target_arch = "aarch64")]
    probe_if_selftest!(selftest, cow_probe(););

    // ── APS-05: 双核并发 EL0 验证 ─────────────────────────────────────────
    // fork 一个**不 yield** 的忙等子进程: 父子各自长期占用一核并停留在 EL0
    // (fork 的任务投送路径会把子进程推到空闲次核). 忙等期间只以极低频率发
    // syscall (print_char), 供内核每核有界诊断 `[SMP] EL0 pid=N cpu=M` 锚定
    // "本核确有 EL0 任务在执行" —— syscall 只能由 EL0 任务发起. 内核侧上限
    // 4 行/核, 故此处打印 8 次足以覆盖; 之后静默自增 (仍不 yield, 两核不空闲).
    runtime_probes(selftest);

    // P3 D6 端到端验证: 常驻 TCP echo 服务端 (双架构), 只在自测载荷下起.
    // 由 scripts/qemu_boot_test.sh 的端到端阶段经 hostfwd 入站连接驱动
    // (accept -> recv -> send 回显), 验证 D6 "先建后换" 交接语义; 该脚本已在
    // 头部 export SELFTEST_PAYLOAD=1, 行为不变. 生产启动不监听任何端口.
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    probe_if_selftest!(selftest, {
        let echo = fork();
        if echo == 0 {
            tcp_echo_server();
        }
    });
    idle_reap();
}

/// 进程/地址空间生命周期探针: 两次 fork+wait 的延迟释放、KPTI 高半区隔离.
///
/// 单独成函数只为让 `_start` 保持在 clippy 的百行上限内; 语句顺序与语义同原内联段.
fn vm_lifecycle_probes(selftest: bool) {
    if !selftest {
        return;
    }
    let child1 = fork();
    if child1 == 0 {
        proc_exit(0);
    }
    let _ = wait_pid(i32::try_from(child1).expect("fork 返回的 pid 超出 i32"));
    print_char(b'Y');
    print_char(b'\n');
    // 第二次 fork：子进程退出时再次结算 release_lock，出口排空上一次滞留的 pending 帧，
    // 帧真正归还 PMM，使延迟释放路径被完整执行
    let child2 = fork();
    if child2 == 0 {
        proc_exit(0);
    }
    let _ = wait_pid(i32::try_from(child2).expect("fork 返回的 pid 超出 i32"));
    // KPTI-09: 探针子进程以 EL0 读取内核镜像高半区别名 —— 预期内核
    // (x86_64 #PF / aarch64 同步异常) 终止该子进程, 故该读取**不会返回值**。
    // 父进程以退出码判定: 非 0 ⇒ 隔离生效; 读到值 ⇒ 子进程打印 FAIL 并以 0 退出。
    let probe = fork();
    if probe == 0 {
        // SAFETY: 故意以用户态解引用内核高半区别名。该地址不在用户视图内,
        // 预期触发异常并由内核终止本进程; 此处**不**假设任何可读内容。
        let byte = unsafe { core::ptr::read_volatile(KERNEL_IMAGE_ALIAS as *const u8) };
        // 执行到此 ⇒ 内核高半区可被用户态读取, 隔离失效。
        print("[KPTI] FAIL: kernel high-half readable from EL0, byte=");
        print_dec(i64::from(byte));
        print_char(b'\n');
        proc_exit(0);
    }
    let probe_pid = i32::try_from(probe).expect("fork 返回的 pid 超出 i32");
    if wait_pid(probe_pid) != 0 {
        print("[KPTI] EL0 kernel high-half access denied (pid=");
        print_dec(i64::from(probe_pid));
        println(")");
    } else {
        print("[KPTI] FAIL: EL0 kernel high-half access was NOT denied (pid=");
        print_dec(i64::from(probe_pid));
        println(")");
    }
}

/// 运行期观测探针: 双核忙等、EEVDF 快照、IPv6/UDP/组播/DNS 探测.
///
/// 单独成函数的理由同上; 这些探针必须在末尾 TCP echo fork 之前同步完成.
fn runtime_probes(selftest: bool) {
    if !selftest {
        return;
    }
    let busy = fork();
    if busy == 0 {
        busy_wait(b'.');
    }

    // ── K-07b 批3: EEVDF 运行期观测导出 ─────────────────────────────────
    // 先睡 200ms 再醒来, 使本进程在 EEVDF 运行队列留下一次真实的睡眠→唤醒
    // 等待样本 (唤醒入队记时间戳, 被拣出时计入等待时延); busy 子进程同时
    // 占住次核, 使逐核账目与线程组 lag 汇总都有可观测的可运行任务.
    // 快照只读调度账目, 输出走内核串口 (procfs 未接 VFS), 返回值 = 上报
    // 的在线 CPU 数.
    delay_ms(200);
    let snap_cpus = sched_snapshot();
    print("[SCHED-USER] snapshot cpus=");
    print_dec(snap_cpus);
    print_char(b'\n');

    // P6a SLAAC 联调: 用户态 IPv6 UDP 收发探针 (仅 x86_64 — 联调在 x86_64
    // tap + 宿主 dnsmasq RA 下进行; aarch64 无对应 NIC/RA 环境, 不探).
    // 探针占用并释放一个 smoltcp fd; smoltcp FD 位图全局共享, 若与 echo
    // 子进程 accept 并发会扰动其 fd 取值 (FD 回收断言失去确定性), 故须在
    // echo fork **之前**同步完成.
    #[cfg(target_arch = "x86_64")]
    ipv6_udp_probe();
    // P4 D9 端到端验证: UDP 连接态探针 (connect/getpeername/getsockname, 纯本地
    // 状态确定性强). 同 ipv6 探针约束 —— 须在 echo fork 前同步完成并释放 fd.
    #[cfg(target_arch = "x86_64")]
    udp_connect_probe();
    // D11 端到端验证: IPv4 组播成员管理 + 组播报文接收 (仅 x86_64). 依赖宿主
    // 注入器 (scripts/qemu_mcast_test.sh) 持续送帧; 无注入时有界重试后 FAIL 并继续.
    // 同 ipv6 探针约束 —— 须在 echo fork 前同步完成并释放 fd.
    #[cfg(target_arch = "x86_64")]
    mcast_probe();
    // P4 D9 recvfrom 活体对端回填腿: 经已连接 UDP 实际收发 + 校验 src 回填.
    // 依赖宿主回显服务 (qemu_boot_test.sh e2e 阶段起), 无应答者时有界重试后 FAIL
    // 并继续 (与 ipv6_udp_probe 同款容错). 须在 echo fork 前同步完成并释放 fd.
    #[cfg(target_arch = "x86_64")]
    udp_echo_probe();
    // DHCPv6 运行时策略配置面 (#298): set/get 往返 + enabled 开关 + 非法拒收.
    // 纯配置 syscall, 不依赖网络/NIC, 双架构通用; 末尾恢复基线不扰动后续探针.
    dhcpv6_policy_probe();
    // DNS 双栈 E1 端到端验证: 经 EG_GETADDRINFO 解析 AAAA 记录 (仅 x86_64).
    // 依赖宿主 dnsmasq 经 DHCPv6 选项 23 下发 IPv6 DNS + 本地 AAAA 记录
    // (qemu_slaac_test.sh dhcpv6 模式); SLAAC 模式无 DNS, 有界重试后 FAIL 并继续.
    // 不占用户 fd (DNS 查询槽为内核内部), 但仍须在 echo fork 前同步完成.
    #[cfg(target_arch = "x86_64")]
    dns_getaddrinfo_probe();
}

/// 档 B: 键盘输入端到端探针 (仅测试载荷注入 `/opt/edgine-test/share/kbd-in` 时运行).
///
/// 证明链: PS/2 IRQ → active VT 输入环 → `read(0)` 阻塞 (空环 EAGAIN + 轮询
/// 睡眠) → 取到字符. 读的 fd 0 是 [`install_stdio`] 装出来的真实终端对象,
/// 不是 syscall 旁路.
#[cfg(target_arch = "x86_64")]
fn kbd_read_probe(enabled: bool) {
    if !enabled {
        return;
    }
    println("[KBD-IN] wait");
    let mut buf = [0u8; 1];
    let n = fs_read(0, &mut buf);
    print("[KBD-IN] n=");
    print_dec(i64::from(n));
    if n == 1 {
        print(" ch=");
        print_char(buf[0]);
    }
    print_char(b'\n');
}

/// GFX-1 evdev 共用: 位图指定键码是否置位.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn evdev_bit_set(bits: &[u8], code: u16) -> bool {
    let idx = usize::from(code / 8);
    idx < bits.len() && (bits[idx] & (1u8 << (code % 8))) != 0
}

/// GFX-1 x86_64: 字节前缀比较 (NUL 结尾字段).
#[cfg(target_arch = "x86_64")]
fn evdev_prefix(name: &[u8], prefix: &[u8]) -> bool {
    name.len() >= prefix.len() && &name[..prefix.len()] == prefix
}

/// GFX-1 evdev 共用: 在 `timeout_ms` 内等待并读取一条 24 字节事件.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn evdev_read_one(fd: i32, timeout_ms: i32) -> Option<userlib::sys::evdev::InputEvent> {
    let mut pfd = [PollFd {
        fd,
        events: POLLIN,
        revents: 0,
    }];
    let rc = poll(&mut pfd, timeout_ms);
    if rc <= 0 || (pfd[0].revents & POLLIN) == 0 {
        return None;
    }
    let mut raw = [0u8; 24];
    let n = fs_read(fd, &mut raw);
    if n != 24 {
        return None;
    }
    userlib::sys::evdev::InputEvent::decode(&raw)
}

/// GFX-1 x86_64: 校验通用 ioctl 子集 (版本/身份/名称/事件类型/按键/相对轴/未知请求).
#[cfg(target_arch = "x86_64")]
fn evdev_check_common(fd: i32, expect_name: &[u8], has_rel: bool) -> bool {
    use userlib::sys::evdev::{
        BTN_LEFT, EV_KEY, EV_REL, EV_SYN, EVDEV_VERSION, EVIOCGID, EVIOCGVERSION, InputId, KEY_A,
        REL_X, REL_Y, eviocgbits, eviocgname,
    };
    let mut version: i32 = 0;
    let rc_v = ioctl(
        fd,
        u64::from(EVIOCGVERSION),
        (&raw mut version).cast::<u8>() as u64,
    );
    let mut id = InputId::default();
    let rc_id = ioctl(fd, u64::from(EVIOCGID), (&raw mut id).cast::<u8>() as u64);
    let mut name = [0u8; 64];
    let rc_name = ioctl(fd, u64::from(eviocgname(64)), name.as_mut_ptr() as u64);
    let mut types = [0u8; 8];
    let rc_types = ioctl(fd, u64::from(eviocgbits(0, 8)), types.as_mut_ptr() as u64);
    let mut keys = [0u8; 64];
    let rc_keys = ioctl(
        fd,
        u64::from(eviocgbits(u32::from(EV_KEY), 64)),
        keys.as_mut_ptr() as u64,
    );
    let mut rels = [0u8; 8];
    let rc_rels = ioctl(
        fd,
        u64::from(eviocgbits(u32::from(EV_REL), 8)),
        rels.as_mut_ptr() as u64,
    );
    let rc_bad = ioctl(fd, 0xDEAD_BEEF, 1);
    let ok_version = rc_v == 0 && version == EVDEV_VERSION;
    let ok_id = rc_id == 0 && id.bustype != 0;
    let ok_name = rc_name > 0 && evdev_prefix(&name, expect_name);
    let ok_types = rc_types == 8 && evdev_bit_set(&types, EV_SYN) && evdev_bit_set(&types, EV_KEY);
    // 键盘能力锚点为 KEY_A, 鼠标能力锚点为 BTN_LEFT (位于 0x110, 需 64 字节位图).
    let anchor_key = if has_rel { BTN_LEFT } else { KEY_A };
    let ok_keys = rc_keys == 64 && evdev_bit_set(&keys, anchor_key);
    let ok_rels = if has_rel {
        rc_rels == 8 && evdev_bit_set(&rels, REL_X) && evdev_bit_set(&rels, REL_Y)
    } else {
        rc_rels == 8
    };
    let ok_bad = rc_bad == -25; // -ENOTTY
    let all = ok_version && ok_id && ok_name && ok_types && ok_keys && ok_rels && ok_bad;
    if !all {
        line(|w| {
            w.s("[EVDEV] FAIL ioctl v=")
                .d(i64::from(rc_v))
                .s("/")
                .d(i64::from(version))
                .s(" id=")
                .d(i64::from(rc_id))
                .s("/")
                .d(i64::from(id.bustype))
                .s(" name=")
                .d(i64::from(rc_name))
                .s("/")
                .d(i64::from(ok_name))
                .s(" types=")
                .d(i64::from(ok_types))
                .s(" keys=")
                .d(i64::from(ok_keys))
                .s(" rels=")
                .d(i64::from(ok_rels))
                .s(" bad=")
                .d(i64::from(rc_bad));
        });
    }
    all
}

/// GFX-1 x86_64: `/dev/input` 目录枚举与不存在节点负控制.
#[cfg(target_arch = "x86_64")]
fn evdev_dir_and_missing() -> (bool, i32) {
    let mut dir_ok = false;
    let dir_fd = fs_open(b"/dev/input\0", O_RDONLY, 0);
    if dir_fd >= 0 {
        for _ in 0..8 {
            let mut entry = UserDirEntry {
                node: 0,
                file_type: 0,
                name: [0u8; 256],
            };
            let rc = fs_readdir(dir_fd, &mut entry);
            if rc <= 0 {
                break;
            }
            if evdev_prefix(&entry.name, b"event0") {
                dir_ok = true;
                break;
            }
        }
        let _ = fs_close(dir_fd);
    }
    let missing = fs_open(b"/dev/input/event9\0", O_RDONLY, 0);
    (dir_ok, missing)
}

/// GFX-1 x86_64: 阻塞 read 收齐 `KEY_A` 按下/释放与两次 `SYN_REPORT`.
#[cfg(target_arch = "x86_64")]
fn evdev_wait_key_a(fd: i32) -> (bool, bool, i32) {
    use userlib::sys::evdev::{EV_KEY, EV_SYN, InputEvent, KEY_A, SYN_REPORT};
    let mut raw = [0u8; 24];
    let n = fs_read(fd, &mut raw);
    let mut kbd_press = false;
    let mut kbd_release = false;
    let mut kbd_syns = 0i32;
    if n == 24
        && let Some(ev) = InputEvent::decode(&raw)
    {
        if ev.ev_type == EV_KEY && ev.code == KEY_A && ev.value == 1 {
            kbd_press = true;
        }
        if ev.ev_type == EV_SYN && ev.code == SYN_REPORT {
            kbd_syns += 1;
        }
    }
    let mut steps = 0;
    while !(kbd_press && kbd_release && kbd_syns >= 2) && steps < 12 {
        steps += 1;
        let Some(ev) = evdev_read_one(fd, 5000) else {
            break;
        };
        if ev.ev_type == EV_KEY && ev.code == KEY_A {
            if ev.value == 1 {
                kbd_press = true;
            } else if ev.value == 0 {
                kbd_release = true;
            }
        }
        if ev.ev_type == EV_SYN && ev.code == SYN_REPORT {
            kbd_syns += 1;
        }
    }
    (kbd_press, kbd_release, kbd_syns)
}

/// GFX-1 x86_64: 验证 `Ctrl+Alt+F2` 热键被驱动消费 (事件流含 Ctrl/Alt, 不含 `KEY_F2`).
#[cfg(target_arch = "x86_64")]
fn evdev_wait_hotkey(fd: i32) -> bool {
    use userlib::sys::evdev::{EV_KEY, KEY_F2, KEY_LEFTALT, KEY_LEFTCTRL};
    println("[EVDEV] hotkey-ready");
    let mut saw_ctrl = false;
    let mut saw_ctrl_up = false;
    let mut saw_alt_up = false;
    let mut saw_f2 = false;
    let mut hot_steps = 0;
    while !(saw_ctrl_up && saw_alt_up) && hot_steps < 20 {
        hot_steps += 1;
        let Some(ev) = evdev_read_one(fd, 2000) else {
            break;
        };
        if ev.ev_type == EV_KEY {
            match ev.code {
                KEY_LEFTCTRL => {
                    if ev.value == 1 {
                        saw_ctrl = true;
                    } else if ev.value == 0 {
                        saw_ctrl_up = true;
                    }
                }
                KEY_LEFTALT if ev.value == 0 => saw_alt_up = true,
                KEY_F2 => saw_f2 = true,
                _ => {}
            }
        }
    }
    saw_ctrl && saw_ctrl_up && saw_alt_up && !saw_f2
}

/// GFX-1 x86_64: 鼠标移动与左右键按下/释放链路.
#[cfg(target_arch = "x86_64")]
fn evdev_mouse_sequence(fd: i32) -> bool {
    use userlib::sys::evdev::{BTN_LEFT, EV_KEY, EV_REL, EV_SYN, REL_X, REL_Y, SYN_REPORT};
    println("[EVDEV] mouse-move-ready");
    let mut moved = false;
    let mut move_syn = false;
    let mut move_steps = 0;
    while !(moved && move_syn) && move_steps < 16 {
        move_steps += 1;
        let Some(ev) = evdev_read_one(fd, 6000) else {
            break;
        };
        if ev.ev_type == EV_REL && (ev.code == REL_X || ev.code == REL_Y) && ev.value != 0 {
            moved = true;
        }
        if ev.ev_type == EV_SYN && ev.code == SYN_REPORT {
            move_syn = true;
        }
    }
    if moved && move_syn {
        println("[EVDEV] mouse-move-ok");
    }

    println("[EVDEV] mouse-btn-ready");
    let mut btn_down = false;
    let mut btn_down_syn = false;
    let mut btn_steps = 0;
    while !(btn_down && btn_down_syn) && btn_steps < 16 {
        btn_steps += 1;
        let Some(ev) = evdev_read_one(fd, 6000) else {
            break;
        };
        if ev.ev_type == EV_KEY && ev.code == BTN_LEFT && ev.value == 1 {
            btn_down = true;
        }
        if ev.ev_type == EV_SYN && ev.code == SYN_REPORT {
            btn_down_syn = true;
        }
    }
    if btn_down && btn_down_syn {
        println("[EVDEV] mouse-btn-ok");
    }

    println("[EVDEV] mouse-btnup-ready");
    let mut btn_up = false;
    let mut btn_up_syn = false;
    let mut up_steps = 0;
    while !(btn_up && btn_up_syn) && up_steps < 16 {
        up_steps += 1;
        let Some(ev) = evdev_read_one(fd, 6000) else {
            break;
        };
        if ev.ev_type == EV_KEY && ev.code == BTN_LEFT && ev.value == 0 {
            btn_up = true;
        }
        if ev.ev_type == EV_SYN && ev.code == SYN_REPORT {
            btn_up_syn = true;
        }
    }
    if btn_up && btn_up_syn {
        println("[EVDEV] mouse-btnup-ok");
    }
    moved && move_syn && btn_down && btn_down_syn && btn_up && btn_up_syn
}

/// GFX-1 evdev 端到端探针 (仅 x86_64, 仅测试载荷注入 `input-evdev` 标记时运行).
///
/// 覆盖:
/// 1. `/dev/input/event0` (键盘) 与 `event1` (鼠标) 的 `EVIOCGVERSION` /
///    `EVIOCGID` / `EVIOCGNAME` / `EVIOCGBIT`, 未知 ioctl 返回 `-ENOTTY`,
///    小缓冲 read 返回 `-EINVAL`, 不存在节点返回 `-ENOENT`;
/// 2. 键盘阻塞 read 由 IRQ1 → evdev 队列 → `wake_token` 唤醒, 完整收到
///    `KEY_A` 按下/释放与两次 `SYN_REPORT`;
/// 3. `Ctrl+Alt+F2` 热键被键盘驱动消费: 事件流含 Ctrl/Alt, 不含 `KEY_F2`;
/// 4. 鼠标 IRQ12 报文 → `REL_X/REL_Y`、`BTN_LEFT` 按下/释放与同步报告.
#[cfg(target_arch = "x86_64")]
fn evdev_probe(enabled: bool) {
    if !enabled {
        return;
    }

    let (dir_ok, missing) = evdev_dir_and_missing();

    // ── 1) 键盘 ioctl 与阻塞读唤醒 ──
    let kbd = fs_open(b"/dev/input/event0\0", O_RDONLY, 0);
    if kbd < 0 {
        println("[EVDEV] FAIL: open event0 failed");
        return;
    }
    let kbd_ioctl_ok = evdev_check_common(kbd, b"edgine-ps2-key", false);
    let mut short = [0u8; 8];
    let short_rc = fs_read(kbd, &mut short);
    let short_ok = short_rc == -22;

    // 打印 ready 后阻塞在 read: 只有 IRQ1 → evdev 队列 → wake_token 全链通才返回.
    println("[EVDEV] kbd-ready");
    let (kbd_press, kbd_release, kbd_syns) = evdev_wait_key_a(kbd);
    let hotkey_ok = evdev_wait_hotkey(kbd);
    let _ = fs_close(kbd);

    // ── 2) 鼠标 ioctl + 移动/按键链路 ──
    let mouse = fs_open(b"/dev/input/event1\0", O_RDONLY, 0);
    if mouse < 0 {
        println("[EVDEV] FAIL: open event1 failed");
        return;
    }
    let mouse_ioctl_ok = evdev_check_common(mouse, b"edgine-ps2-mouse", true);
    let mouse_ok = evdev_mouse_sequence(mouse);
    let _ = fs_close(mouse);

    let ok = dir_ok
        && missing == -2
        && kbd_ioctl_ok
        && short_ok
        && kbd_press
        && kbd_release
        && kbd_syns >= 2
        && hotkey_ok
        && mouse_ioctl_ok
        && mouse_ok;
    if ok {
        println("[EVDEV] PASS: ioctl+read+poll+hotkey+mouse");
    } else {
        line(|w| {
            w.s("[EVDEV] FAIL: dir=")
                .d(i64::from(dir_ok))
                .s(" missing=")
                .d(i64::from(missing == -2))
                .s(" kioctl=")
                .d(i64::from(kbd_ioctl_ok))
                .s(" short=")
                .d(i64::from(short_rc))
                .s(" press=")
                .d(i64::from(kbd_press))
                .s(" release=")
                .d(i64::from(kbd_release))
                .s(" syn=")
                .d(i64::from(kbd_syns))
                .s(" hot=")
                .d(i64::from(hotkey_ok))
                .s(" mioctl=")
                .d(i64::from(mouse_ioctl_ok))
                .s(" mouse=")
                .d(i64::from(mouse_ok));
        });
    }
}

/// GFX-2/3: 按扫描输出布局生成纯色像素字节 (返回 `(字节, 每像素字节数)`).
fn drm_solid_pixel(bpp: u32, fourcc: u32, rgb: (u8, u8, u8)) -> ([u8; 4], usize) {
    use userlib::sys::drm::{
        DRM_FORMAT_ABGR8888, DRM_FORMAT_ARGB8888, DRM_FORMAT_BGR888, DRM_FORMAT_BGRA8888,
        DRM_FORMAT_BGRX8888, DRM_FORMAT_RGB565, DRM_FORMAT_RGB888, DRM_FORMAT_RGBA8888,
        DRM_FORMAT_RGBX8888, DRM_FORMAT_XBGR8888, DRM_FORMAT_XRGB8888,
    };
    let (r, g, b) = rgb;
    match (bpp, fourcc) {
        (16, DRM_FORMAT_RGB565) => {
            let v = (u16::from(r >> 3) << 11) | (u16::from(g >> 2) << 5) | u16::from(b >> 3);
            let [lo, hi] = v.to_le_bytes();
            ([lo, hi, 0, 0], 2)
        }
        (24, DRM_FORMAT_RGB888) => ([b, g, r, 0], 3),
        (24, DRM_FORMAT_BGR888) => ([r, g, b, 0], 3),
        (32, DRM_FORMAT_XRGB8888 | DRM_FORMAT_ARGB8888) => ([b, g, r, 0xFF], 4),
        (32, DRM_FORMAT_XBGR8888 | DRM_FORMAT_ABGR8888) => ([r, g, b, 0xFF], 4),
        (32, DRM_FORMAT_RGBX8888 | DRM_FORMAT_RGBA8888) => ([0xFF, b, g, r], 4),
        (32, DRM_FORMAT_BGRX8888 | DRM_FORMAT_BGRA8888) => ([0xFF, r, g, b], 4),
        _ => ([0, 0, 0, 0], 0),
    }
}

/// GFX-2: ADDFB2 的候选 fourcc 列表 (按模式 bpp; 顺序覆盖全部兼容布局).
fn drm_fourcc_candidates(bpp: u32) -> &'static [u32] {
    use userlib::sys::drm::{
        DRM_FORMAT_ABGR8888, DRM_FORMAT_ARGB8888, DRM_FORMAT_BGR888, DRM_FORMAT_BGRA8888,
        DRM_FORMAT_BGRX8888, DRM_FORMAT_RGB565, DRM_FORMAT_RGB888, DRM_FORMAT_RGBA8888,
        DRM_FORMAT_RGBX8888, DRM_FORMAT_XBGR8888, DRM_FORMAT_XRGB8888,
    };
    match bpp {
        16 => &[DRM_FORMAT_RGB565],
        24 => &[DRM_FORMAT_RGB888, DRM_FORMAT_BGR888],
        _ => &[
            DRM_FORMAT_XRGB8888,
            DRM_FORMAT_ARGB8888,
            DRM_FORMAT_XBGR8888,
            DRM_FORMAT_ABGR8888,
            DRM_FORMAT_RGBX8888,
            DRM_FORMAT_RGBA8888,
            DRM_FORMAT_BGRX8888,
            DRM_FORMAT_BGRA8888,
        ],
    }
}

/// GFX-2: 按行距/宽度/像素布局把映射缓冲填成纯色 (行尾填充字节不动).
fn drm_fill(addr: u64, width: u32, height: u32, pitch: u32, pixel: [u8; 4], pixlen: usize) {
    let row_bytes = usize::try_from(width).unwrap_or(0) * pixlen;
    // SAFETY: `addr` 来自成功返回的 `mmap(..., MAP_SHARED, fd, map_offset)`,
    // 映射长度覆盖 `pitch * height` 字节且 `PROT_WRITE`; 每行切片严格限制在
    // `row_bytes <= pitch` 内, 调用期间映射未解除.
    unsafe {
        for y in 0..usize::try_from(height).unwrap_or(0) {
            let row_addr = addr + (y as u64) * u64::from(pitch);
            let row = core::slice::from_raw_parts_mut(row_addr as *mut u8, row_bytes);
            for px in row.chunks_exact_mut(pixlen) {
                px.copy_from_slice(&pixel[..pixlen]);
            }
        }
    }
}

/// GFX-2: 创建 dumb buffer 并回读实际宽高/行距/长度填充.
fn drm_make_dumb(
    fd: i32,
    width: u32,
    height: u32,
    bpp: u32,
    step: &str,
) -> Option<(u32, u32, u64)> {
    use userlib::sys::drm::{DRM_IOCTL_MODE_CREATE_DUMB, DrmModeCreateDumb};
    let mut req = DrmModeCreateDumb {
        width,
        height,
        bpp,
        ..DrmModeCreateDumb::default()
    };
    let rc = userlib::sys::ioctl(
        fd,
        u64::from(DRM_IOCTL_MODE_CREATE_DUMB),
        (&raw mut req).cast::<u8>() as u64,
    );
    let min_pitch = width.saturating_mul(bpp / 8);
    if rc != 0 || req.handle == 0 || req.pitch < min_pitch || req.size == 0 {
        line(|w| {
            w.s("[DRM] FAIL step=").s(step).s(" rc=").d(i64::from(rc));
        });
        return None;
    }
    Some((req.handle, req.pitch, req.size))
}

/// GFX-2: `MAP_DUMB` 并 `mmap` 映射 dumb buffer, 返回 (映射地址, 偏移).
fn drm_map_dumb(fd: i32, handle: u32, aligned_len: u64, step: &str) -> Option<(u64, u64)> {
    use userlib::sys::drm::{DRM_IOCTL_MODE_MAP_DUMB, DrmModeMapDumb};
    let mut req = DrmModeMapDumb {
        handle,
        ..DrmModeMapDumb::default()
    };
    let rc = userlib::sys::ioctl(
        fd,
        u64::from(DRM_IOCTL_MODE_MAP_DUMB),
        (&raw mut req).cast::<u8>() as u64,
    );
    if rc != 0 || req.offset == 0 || req.pad != 0 {
        line(|w| {
            w.s("[DRM] FAIL step=").s(step).s(" rc=").d(i64::from(rc));
        });
        return None;
    }
    let addr = mmap(
        0,
        aligned_len,
        PROT_READ | PROT_WRITE,
        MAP_SHARED,
        fd,
        req.offset.cast_signed(),
    );
    if addr <= 0 {
        line(|w| {
            w.s("[DRM] FAIL step=").s(step).s(" mmap=").d(addr);
        });
        return None;
    }
    Some((addr.cast_unsigned(), req.offset))
}

macro_rules! drm_fail_rc {
    ($step:expr, $rc:expr) => {
        line(|w| {
            w.s("[DRM] FAIL step=").s($step).s(" rc=").d(i64::from($rc));
        });
    };
}

macro_rules! drm_need {
    ($cond:expr, $step:expr) => {
        if !$cond {
            line(|w| {
                w.s("[DRM] FAIL step=").s($step);
            });
            return Err(());
        }
    };
}

macro_rules! drm_rc_eq {
    ($expr:expr, $want:expr, $step:expr) => {{
        let rc = $expr;
        if rc != $want {
            drm_fail_rc!($step, rc);
            return Err(());
        }
    }};
}

/// GFX-2: 检查 `/dev/dri` 目录项、缺失节点与打开 `/dev/dri/card0`.
fn drm_open_card() -> Result<i32, ()> {
    let mut dir_ok = false;
    let dir_fd = fs_open(b"/dev/dri\0", O_RDONLY, 0);
    if dir_fd >= 0 {
        for _ in 0..8 {
            let mut entry = UserDirEntry {
                node: 0,
                file_type: 0,
                name: [0u8; 256],
            };
            let rc = fs_readdir(dir_fd, &mut entry);
            if rc <= 0 {
                break;
            }
            if entry.name.starts_with(b"card0") && entry.name.get(5).copied() == Some(0) {
                dir_ok = true;
            }
        }
        let _ = fs_close(dir_fd);
    }
    drm_need!(dir_ok, "dir");
    drm_rc_eq!(
        fs_open(b"/dev/dri/renderD128\0", O_RDONLY, 0),
        -2,
        "missing_render"
    );
    drm_rc_eq!(
        fs_open(b"/dev/dri/controlD64\0", O_RDONLY, 0),
        -2,
        "missing_control"
    );
    let fd = fs_open(b"/dev/dri/card0\0", O_RDWR, 0);
    if fd < 0 {
        drm_fail_rc!("open", fd);
        return Err(());
    }
    Ok(fd)
}

/// GFX-2: `VERSION` 正例与截断/坏指针负控制.
fn drm_check_version(fd: i32) -> Result<(), ()> {
    use userlib::sys::drm::{DRM_IOCTL_VERSION, DrmVersion};
    use userlib::sys::ioctl;
    let mut name_buf = [0u8; 16];
    let mut date_buf = [0u8; 8];
    let mut desc_buf = [0u8; 48];
    let mut ver = DrmVersion {
        name_len: name_buf.len(),
        name: name_buf.as_mut_ptr() as u64,
        date_len: date_buf.len(),
        date: date_buf.as_mut_ptr() as u64,
        desc_len: desc_buf.len(),
        desc: desc_buf.as_mut_ptr() as u64,
        ..DrmVersion::default()
    };
    drm_rc_eq!(
        ioctl(
            fd,
            u64::from(DRM_IOCTL_VERSION),
            (&raw mut ver).cast::<u8>() as u64
        ),
        0,
        "version"
    );
    drm_need!(
        ver.version_major == 0
            && ver.version_minor == 1
            && ver.name_len == 7
            && name_buf.starts_with(b"edgine\0")
            && date_buf.starts_with(b"2026\0")
            && desc_buf.starts_with(b"Edgine"),
        "version_fields"
    );
    let mut tiny = [0u8; 2];
    let mut ver_tiny = DrmVersion {
        name_len: tiny.len(),
        name: tiny.as_mut_ptr() as u64,
        ..DrmVersion::default()
    };
    drm_rc_eq!(
        ioctl(
            fd,
            u64::from(DRM_IOCTL_VERSION),
            (&raw mut ver_tiny).cast::<u8>() as u64
        ),
        0,
        "version_trunc"
    );
    drm_need!(
        ver_tiny.name_len == 7 && &tiny == b"ed",
        "version_trunc_out"
    );
    drm_rc_eq!(
        ioctl(fd, u64::from(DRM_IOCTL_VERSION), 0),
        -14,
        "version_fault"
    );
    Ok(())
}

/// GFX-2: `GET_CAP` 正例/未知能力负控制, 返回首选每像素位数.
fn drm_check_caps(fd: i32) -> Result<u32, ()> {
    use userlib::sys::drm::{
        DRM_CAP_DUMB_BUFFER, DRM_CAP_DUMB_PREFERRED_DEPTH, DRM_CAP_PRIME, DRM_IOCTL_GET_CAP,
        DrmGetCap,
    };
    use userlib::sys::ioctl;
    let mut cap = DrmGetCap {
        capability: DRM_CAP_DUMB_BUFFER,
        ..DrmGetCap::default()
    };
    drm_rc_eq!(
        ioctl(
            fd,
            u64::from(DRM_IOCTL_GET_CAP),
            (&raw mut cap).cast::<u8>() as u64
        ),
        0,
        "cap_dumb"
    );
    drm_need!(cap.value == 1, "cap_dumb_value");
    let mut cap_depth = DrmGetCap {
        capability: DRM_CAP_DUMB_PREFERRED_DEPTH,
        ..DrmGetCap::default()
    };
    drm_rc_eq!(
        ioctl(
            fd,
            u64::from(DRM_IOCTL_GET_CAP),
            (&raw mut cap_depth).cast::<u8>() as u64
        ),
        0,
        "cap_depth"
    );
    let bpp = u32::try_from(cap_depth.value).unwrap_or(0);
    drm_need!(bpp == 16 || bpp == 24 || bpp == 32, "cap_depth_value");
    let mut cap_prime = DrmGetCap {
        capability: DRM_CAP_PRIME,
        ..DrmGetCap::default()
    };
    drm_rc_eq!(
        ioctl(
            fd,
            u64::from(DRM_IOCTL_GET_CAP),
            (&raw mut cap_prime).cast::<u8>() as u64
        ),
        0,
        "cap_prime"
    );
    drm_need!(cap_prime.value == 0, "cap_prime_value");
    let mut cap_bad = DrmGetCap {
        capability: 99,
        ..DrmGetCap::default()
    };
    drm_rc_eq!(
        ioctl(
            fd,
            u64::from(DRM_IOCTL_GET_CAP),
            (&raw mut cap_bad).cast::<u8>() as u64
        ),
        -22,
        "cap_unknown"
    );
    Ok(bpp)
}

/// GFX-2: `GETRESOURCES` 计数与 ID 数组查询.
fn drm_check_resources(fd: i32) -> Result<(), ()> {
    use userlib::sys::drm::{DRM_IOCTL_MODE_GETRESOURCES, DrmModeCardRes};
    use userlib::sys::ioctl;
    let mut res = DrmModeCardRes::default();
    drm_rc_eq!(
        ioctl(
            fd,
            u64::from(DRM_IOCTL_MODE_GETRESOURCES),
            (&raw mut res).cast::<u8>() as u64
        ),
        0,
        "resources"
    );
    drm_need!(
        res.count_crtcs == 1
            && res.count_connectors == 1
            && res.count_encoders == 1
            && res.count_fbs == 0,
        "resources_counts"
    );
    let mut fbs = [0u32; 4];
    let mut crtcs = [0u32; 4];
    let mut connectors = [0u32; 4];
    let mut encoders = [0u32; 4];
    let mut res_arr = DrmModeCardRes {
        fbs_ptr: fbs.as_mut_ptr() as u64,
        crtcs_ptr: crtcs.as_mut_ptr() as u64,
        connectors_ptr: connectors.as_mut_ptr() as u64,
        encoders_ptr: encoders.as_mut_ptr() as u64,
        count_fbs: 4,
        count_crtcs: 4,
        count_connectors: 4,
        count_encoders: 4,
        ..DrmModeCardRes::default()
    };
    drm_rc_eq!(
        ioctl(
            fd,
            u64::from(DRM_IOCTL_MODE_GETRESOURCES),
            (&raw mut res_arr).cast::<u8>() as u64
        ),
        0,
        "resources_arrays"
    );
    drm_need!(
        crtcs[0] == 1 && connectors[0] == 1 && encoders[0] == 1,
        "resources_ids"
    );
    Ok(())
}

/// GFX-2/3: 唯一编码器与连接器基本字段查询, 返回连接器报告的模式数.
fn drm_check_encoder_connector(fd: i32) -> Result<u32, ()> {
    use userlib::sys::drm::{
        DRM_IOCTL_MODE_GETCONNECTOR, DRM_IOCTL_MODE_GETENCODER, DrmModeGetConnector,
        DrmModeGetEncoder,
    };
    use userlib::sys::ioctl;
    let mut enc = DrmModeGetEncoder {
        encoder_id: 1,
        ..DrmModeGetEncoder::default()
    };
    drm_rc_eq!(
        ioctl(
            fd,
            u64::from(DRM_IOCTL_MODE_GETENCODER),
            (&raw mut enc).cast::<u8>() as u64
        ),
        0,
        "encoder"
    );
    drm_need!(
        enc.encoder_type == 5 && enc.crtc_id == 1 && enc.possible_crtcs == 1,
        "encoder_fields"
    );
    let mut conn = DrmModeGetConnector {
        connector_id: 1,
        ..DrmModeGetConnector::default()
    };
    drm_rc_eq!(
        ioctl(
            fd,
            u64::from(DRM_IOCTL_MODE_GETCONNECTOR),
            (&raw mut conn).cast::<u8>() as u64
        ),
        0,
        "connector"
    );
    drm_need!(
        (conn.count_modes == 1 || conn.count_modes == 3)
            && conn.count_encoders == 1
            && conn.connection == 1
            && conn.encoder_id == 1
            && conn.connector_type == 15,
        "connector_fields"
    );
    Ok(conn.count_modes)
}

/// GFX-2/3: 查询连接器全部受支持模式 (最多 4 项), 校验首选标记唯一.
fn drm_query_modes(fd: i32) -> Result<([userlib::sys::drm::DrmModeModeinfo; 4], usize), ()> {
    use userlib::sys::drm::{
        DRM_IOCTL_MODE_GETCONNECTOR, DRM_MODE_TYPE_PREFERRED, DrmModeGetConnector, DrmModeModeinfo,
    };
    use userlib::sys::ioctl;
    let mut modes = [DrmModeModeinfo::default(); 4];
    let mut conn_enc = [0u32; 1];
    let mut conn = DrmModeGetConnector {
        connector_id: 1,
        modes_ptr: modes.as_mut_ptr() as u64,
        encoders_ptr: conn_enc.as_mut_ptr() as u64,
        count_modes: 4,
        count_encoders: 1,
        ..DrmModeGetConnector::default()
    };
    drm_rc_eq!(
        ioctl(
            fd,
            u64::from(DRM_IOCTL_MODE_GETCONNECTOR),
            (&raw mut conn).cast::<u8>() as u64
        ),
        0,
        "connector_modes"
    );
    let mode_count = usize::try_from(conn.count_modes).unwrap_or(0);
    drm_need!(
        (mode_count == 1 || mode_count == 3) && conn_enc[0] == 1,
        "connector_modes_count"
    );
    let mut preferred = 0usize;
    for mode in &modes[..mode_count] {
        drm_need!(mode.hdisplay > 0 && mode.vdisplay > 0, "mode_fields");
        if (mode.mode_type & DRM_MODE_TYPE_PREFERRED) != 0 {
            preferred += 1;
        }
    }
    drm_need!(
        preferred == 1 && (modes[0].mode_type & DRM_MODE_TYPE_PREFERRED) != 0,
        "mode_preferred"
    );
    Ok((modes, mode_count))
}

/// GFX-3: 以指定模式 `SETCRTC` 并回读校验 CRTC 状态.
fn drm_setcrtc_mode(
    fd: i32,
    fb_id: u32,
    mode: userlib::sys::drm::DrmModeModeinfo,
    step: &str,
) -> Result<(), ()> {
    use userlib::sys::drm::{DRM_IOCTL_MODE_GETCRTC, DRM_IOCTL_MODE_SETCRTC, DrmModeCrtc};
    use userlib::sys::ioctl;
    let mut conn_id = [1u32; 1];
    let mut sc = DrmModeCrtc {
        set_connectors_ptr: conn_id.as_mut_ptr() as u64,
        count_connectors: 1,
        crtc_id: 1,
        fb_id,
        mode_valid: 1,
        mode,
        ..DrmModeCrtc::default()
    };
    let rc = ioctl(
        fd,
        u64::from(DRM_IOCTL_MODE_SETCRTC),
        (&raw mut sc).cast::<u8>() as u64,
    );
    if rc != 0 {
        line(|w| {
            w.s("[DRM] FAIL step=").s(step).s(" rc=").d(i64::from(rc));
        });
        return Err(());
    }
    let mut got = DrmModeCrtc {
        crtc_id: 1,
        ..DrmModeCrtc::default()
    };
    drm_rc_eq!(
        ioctl(
            fd,
            u64::from(DRM_IOCTL_MODE_GETCRTC),
            (&raw mut got).cast::<u8>() as u64
        ),
        0,
        "getcrtc_after_setcrtc"
    );
    drm_need!(
        got.fb_id == fb_id
            && got.mode_valid == 1
            && got.mode.hdisplay == mode.hdisplay
            && got.mode.vdisplay == mode.vdisplay,
        step
    );
    Ok(())
}

/// GFX-3: 以特定 fourcc 或候选列表创建指定模式的 dumb+fb 并填充纯色.
fn drm_create_kms_frame(
    fd: i32,
    mode: userlib::sys::drm::DrmModeModeinfo,
    fourcc: Option<u32>,
    rgb: (u8, u8, u8),
) -> Result<(u32, u32, u32), ()> {
    use userlib::sys::drm::{DRM_IOCTL_MODE_ADDFB2, DrmModeFbCmd2};
    use userlib::sys::ioctl;
    let width = u32::from(mode.hdisplay);
    let height = u32::from(mode.vdisplay);
    let Some((handle, pitch, size)) = drm_make_dumb(fd, width, height, 32, "kms_dumb") else {
        return Err(());
    };
    let aligned = size.div_ceil(4096) * 4096;
    let Some((addr, _)) = drm_map_dumb(fd, handle, aligned, "kms_map") else {
        return Err(());
    };
    let (fb_id, chosen) = if let Some(want) = fourcc {
        let mut cmd = DrmModeFbCmd2 {
            width,
            height,
            pixel_format: want,
            handles: [handle, 0, 0, 0],
            pitches: [pitch, 0, 0, 0],
            ..DrmModeFbCmd2::default()
        };
        drm_rc_eq!(
            ioctl(
                fd,
                u64::from(DRM_IOCTL_MODE_ADDFB2),
                (&raw mut cmd).cast::<u8>() as u64
            ),
            0,
            "kms_addfb2_exact"
        );
        drm_need!(cmd.fb_id != 0, "kms_addfb2_exact_id");
        (cmd.fb_id, want)
    } else {
        let Some(found) = drm_addfb2_any(fd, width, height, 32, handle, pitch) else {
            line(|w| {
                w.s("[DRM] FAIL step=kms_addfb2_any");
            });
            return Err(());
        };
        found
    };
    let (pixel, pixlen) = drm_solid_pixel(32, chosen, rgb);
    drm_need!(pixlen == 4, "kms_pixel_layout");
    drm_fill(addr, width, height, pitch, pixel, pixlen);
    Ok((handle, fb_id, chosen))
}

/// GFX-3: 等待一帧 `PAGE_FLIP` completion 事件 (复用统一事件字段校验).
fn drm_pageflip_wait(fd: i32, fb_id: u32, user_data: u64, step: &str) -> Result<(), ()> {
    use userlib::sys::drm::{
        DRM_IOCTL_MODE_PAGE_FLIP, DRM_MODE_PAGE_FLIP_EVENT, DrmModeCrtcPageFlip,
    };
    use userlib::sys::ioctl;
    let mut pf = DrmModeCrtcPageFlip {
        crtc_id: 1,
        fb_id,
        flags: DRM_MODE_PAGE_FLIP_EVENT,
        reserved: 0,
        user_data,
    };
    let rc = ioctl(
        fd,
        u64::from(DRM_IOCTL_MODE_PAGE_FLIP),
        (&raw mut pf).cast::<u8>() as u64,
    );
    if rc != 0 {
        line(|w| {
            w.s("[DRM] FAIL step=").s(step).s(" rc=").d(i64::from(rc));
        });
        return Err(());
    }
    drm_wait_flip_event(fd, user_data)
}

/// GFX-3: Bochs KMS 的 `WAIT_VBLANK` — 相对/绝对序列递增与 EVENT 事件投递.
fn drm_check_vblank(fd: i32) -> Result<(), ()> {
    use userlib::sys::drm::{DRM_IOCTL_WAIT_VBLANK, DRM_VBLANK_RELATIVE, DrmWaitVblank};
    use userlib::sys::ioctl;
    let mut rel1 = DrmWaitVblank {
        type_: DRM_VBLANK_RELATIVE,
        sequence: 1,
        ..DrmWaitVblank::default()
    };
    drm_rc_eq!(
        ioctl(
            fd,
            u64::from(DRM_IOCTL_WAIT_VBLANK),
            (&raw mut rel1).cast::<u8>() as u64
        ),
        0,
        "vblank_rel1"
    );
    drm_need!(
        rel1.type_ == DRM_VBLANK_RELATIVE && rel1.sequence > 0,
        "vblank_rel1_fields"
    );
    let seq1 = rel1.sequence;
    let mut rel2 = DrmWaitVblank {
        type_: DRM_VBLANK_RELATIVE,
        sequence: 1,
        ..DrmWaitVblank::default()
    };
    drm_rc_eq!(
        ioctl(
            fd,
            u64::from(DRM_IOCTL_WAIT_VBLANK),
            (&raw mut rel2).cast::<u8>() as u64
        ),
        0,
        "vblank_rel2"
    );
    drm_need!(rel2.sequence > seq1, "vblank_sequence_increases");
    let seq2 = rel2.sequence;

    let mut abs = DrmWaitVblank {
        type_: 0,
        sequence: seq2.saturating_add(1),
        ..DrmWaitVblank::default()
    };
    drm_rc_eq!(
        ioctl(
            fd,
            u64::from(DRM_IOCTL_WAIT_VBLANK),
            (&raw mut abs).cast::<u8>() as u64
        ),
        0,
        "vblank_abs"
    );
    drm_need!(abs.sequence > seq2, "vblank_abs_sequence");
    let seq_abs = abs.sequence;

    drm_check_vblank_event(fd, seq_abs)
}

/// GFX-3: 校验 `WAIT_VBLANK | DRM_VBLANK_EVENT` 排队的事件字段与读取路径.
fn drm_check_vblank_event(fd: i32, after_sequence: u32) -> Result<(), ()> {
    use userlib::sys::drm::{
        DRM_EVENT_VBLANK, DRM_IOCTL_WAIT_VBLANK, DRM_VBLANK_EVENT, DRM_VBLANK_RELATIVE,
        DrmWaitVblank,
    };
    use userlib::sys::ioctl;
    let user_data: u64 = 0xA1B2_C3D4_E5F6_0718;
    let mut ev_req = DrmWaitVblank {
        type_: DRM_VBLANK_RELATIVE | DRM_VBLANK_EVENT,
        sequence: 1,
        arg0: user_data,
        arg1: 0,
    };
    drm_rc_eq!(
        ioctl(
            fd,
            u64::from(DRM_IOCTL_WAIT_VBLANK),
            (&raw mut ev_req).cast::<u8>() as u64
        ),
        0,
        "vblank_event"
    );
    drm_need!(ev_req.sequence > after_sequence, "vblank_event_sequence");
    let mut pollfd = [PollFd {
        fd,
        events: POLLIN,
        revents: 0,
    }];
    let pr = poll(&mut pollfd, 0);
    drm_need!(
        pr >= 1 && (pollfd[0].revents & POLLIN) != 0,
        "vblank_event_poll"
    );
    let mut evbuf = [0u8; 32];
    let ev_len = fs_read(fd, &mut evbuf);
    drm_need!(ev_len == 32, "vblank_event_read");
    let ev_type = u32::from_le_bytes([evbuf[0], evbuf[1], evbuf[2], evbuf[3]]);
    let ev_size = u32::from_le_bytes([evbuf[4], evbuf[5], evbuf[6], evbuf[7]]);
    let ev_ud = u64::from_le_bytes([
        evbuf[8], evbuf[9], evbuf[10], evbuf[11], evbuf[12], evbuf[13], evbuf[14], evbuf[15],
    ]);
    let event_sequence = u32::from_le_bytes([evbuf[24], evbuf[25], evbuf[26], evbuf[27]]);
    let ev_crtc = u32::from_le_bytes([evbuf[28], evbuf[29], evbuf[30], evbuf[31]]);
    drm_need!(
        ev_type == DRM_EVENT_VBLANK
            && ev_size == 32
            && ev_ud == user_data
            && event_sequence == ev_req.sequence
            && ev_crtc == 1,
        "vblank_event_fields"
    );
    Ok(())
}

/// GFX-3: VRAM 回收与耗尽负控制 — 1280x720 临时块销毁后可复用, 再申请一块后
/// 下一次 `CREATE_DUMB` 返回 `-ENOMEM`.
fn drm_check_vram_reuse(fd: i32, bpp: u32) -> Result<(), ()> {
    use userlib::sys::drm::{DRM_IOCTL_MODE_CREATE_DUMB, DrmModeCreateDumb};
    use userlib::sys::ioctl;
    let Some((h_tmp, _, _)) = drm_make_dumb(fd, 1280, 720, bpp, "kms_vram_tmp") else {
        return Err(());
    };
    drm_rc_eq!(drm_destroy_dumb(fd, h_tmp), 0, "kms_destroy_vram_tmp");
    let Some((h_fit, _, _)) = drm_make_dumb(fd, 1280, 720, bpp, "kms_vram_fit") else {
        return Err(());
    };
    let mut over = DrmModeCreateDumb {
        width: 1280,
        height: 720,
        bpp,
        ..DrmModeCreateDumb::default()
    };
    drm_rc_eq!(
        ioctl(
            fd,
            u64::from(DRM_IOCTL_MODE_CREATE_DUMB),
            (&raw mut over).cast::<u8>() as u64
        ),
        -12,
        "kms_vram_exhausted"
    );
    drm_rc_eq!(drm_destroy_dumb(fd, h_fit), 0, "kms_destroy_vram_fit");
    Ok(())
}

/// GFX-3: Bochs KMS 专属验收 — 三模式枚举、非法模式、vblank、双模式翻页、
/// VRAM 回收/耗尽与切回首选模式.
fn drm_kms_extra(
    fd: i32,
    modes: &[userlib::sys::drm::DrmModeModeinfo; 4],
    mode_count: usize,
    bpp: u32,
    fb_b: u32,
) -> Result<(), ()> {
    use userlib::sys::drm::{DRM_IOCTL_MODE_GETCRTC, DRM_IOCTL_MODE_SETCRTC, DrmModeCrtc};
    use userlib::sys::ioctl;
    drm_need!(
        mode_count == 3
            && modes[0].hdisplay == 800
            && modes[0].vdisplay == 600
            && modes[1].hdisplay == 1024
            && modes[1].vdisplay == 768
            && modes[2].hdisplay == 1280
            && modes[2].vdisplay == 720
            && modes[0].vrefresh == 60
            && modes[1].vrefresh == 60
            && modes[2].vrefresh == 60,
        "kms_mode_list"
    );
    println("[DRM] KMS modes=3 preferred=800x600");

    // 不支持的模式必须在 SETCRTC 被拒, 且不改写当前 CRTC.
    let mut bad_mode = modes[0];
    bad_mode.hdisplay = 640;
    bad_mode.vdisplay = 480;
    let mut conn_id = [1u32; 1];
    let mut sc_bad = DrmModeCrtc {
        set_connectors_ptr: conn_id.as_mut_ptr() as u64,
        count_connectors: 1,
        crtc_id: 1,
        fb_id: fb_b,
        mode_valid: 1,
        mode: bad_mode,
        ..DrmModeCrtc::default()
    };
    drm_rc_eq!(
        ioctl(
            fd,
            u64::from(DRM_IOCTL_MODE_SETCRTC),
            (&raw mut sc_bad).cast::<u8>() as u64
        ),
        -22,
        "kms_unsupported_mode"
    );
    let mut got = DrmModeCrtc {
        crtc_id: 1,
        ..DrmModeCrtc::default()
    };
    drm_rc_eq!(
        ioctl(
            fd,
            u64::from(DRM_IOCTL_MODE_GETCRTC),
            (&raw mut got).cast::<u8>() as u64
        ),
        0,
        "kms_getcrtc_after_bad_mode"
    );
    drm_need!(
        got.fb_id == fb_b && got.mode.hdisplay == 800,
        "kms_bad_mode_preserves_crtc"
    );

    drm_check_vblank(fd)?;

    // 模式二 1024x768: 蓝帧 SETCRTC → 黄帧 PAGE_FLIP+event → 截图.
    let (_, fb_mode2_blue, fourcc_m2) = drm_create_kms_frame(fd, modes[1], None, (0, 0, 255))?;
    drm_setcrtc_mode(fd, fb_mode2_blue, modes[1], "kms_setcrtc_mode2")?;
    println("[DRM] kms-mode2-a-ready");
    delay_ms(900);
    delay_ms(900);
    let (_, fb_mode2_yellow, _) =
        drm_create_kms_frame(fd, modes[1], Some(fourcc_m2), (255, 255, 0))?;
    drm_pageflip_wait(
        fd,
        fb_mode2_yellow,
        0x3344_5566_7788_99AA,
        "kms_pageflip_mode2",
    )?;
    println("[DRM] kms-mode2-b-ready");
    delay_ms(900);
    delay_ms(900);
    let mut got_m2 = DrmModeCrtc {
        crtc_id: 1,
        ..DrmModeCrtc::default()
    };
    drm_rc_eq!(
        ioctl(
            fd,
            u64::from(DRM_IOCTL_MODE_GETCRTC),
            (&raw mut got_m2).cast::<u8>() as u64
        ),
        0,
        "kms_getcrtc_mode2"
    );
    drm_need!(
        got_m2.fb_id == fb_mode2_yellow
            && got_m2.mode_valid == 1
            && got_m2.mode.hdisplay == 1024
            && got_m2.mode.vdisplay == 768,
        "kms_crtc_mode2"
    );

    drm_check_vram_reuse(fd, bpp)?;

    // 切回 800x600 绿帧: 验证再次 modeset 与页缓冲切换回落.
    drm_setcrtc_mode(fd, fb_b, modes[0], "kms_switch_back")?;
    println("[DRM] kms-back-ready");
    delay_ms(900);
    delay_ms(900);
    Ok(())
}

/// GFX-2: `GETCRTC` 初始状态与连接器回写查询.
fn drm_check_crtc(fd: i32, mode: userlib::sys::drm::DrmModeModeinfo) -> Result<(), ()> {
    use userlib::sys::drm::{DRM_IOCTL_MODE_GETCRTC, DrmModeCrtc};
    use userlib::sys::ioctl;
    let mut crtc = DrmModeCrtc {
        crtc_id: 1,
        ..DrmModeCrtc::default()
    };
    drm_rc_eq!(
        ioctl(
            fd,
            u64::from(DRM_IOCTL_MODE_GETCRTC),
            (&raw mut crtc).cast::<u8>() as u64
        ),
        0,
        "crtc"
    );
    drm_need!(
        crtc.mode_valid == 0
            && crtc.mode.hdisplay == mode.hdisplay
            && crtc.mode.vdisplay == mode.vdisplay
            && crtc.fb_id == 0,
        "crtc_fields"
    );
    let mut conn_id = [1u32; 1];
    let mut crtc_conn = DrmModeCrtc {
        set_connectors_ptr: conn_id.as_mut_ptr() as u64,
        count_connectors: 1,
        crtc_id: 1,
        ..DrmModeCrtc::default()
    };
    drm_rc_eq!(
        ioctl(
            fd,
            u64::from(DRM_IOCTL_MODE_GETCRTC),
            (&raw mut crtc_conn).cast::<u8>() as u64
        ),
        0,
        "crtc_connectors"
    );
    drm_need!(
        crtc_conn.count_connectors == 1 && conn_id[0] == 1,
        "crtc_connectors_out"
    );
    Ok(())
}

/// GFX-2: 首次 `SET_MASTER` 与重复调用幂等.
fn drm_acquire_master(fd: i32) -> Result<(), ()> {
    use userlib::sys::drm::DRM_IOCTL_SET_MASTER;
    use userlib::sys::ioctl;
    drm_rc_eq!(
        ioctl(fd, u64::from(DRM_IOCTL_SET_MASTER), 0),
        0,
        "set_master"
    );
    drm_rc_eq!(
        ioctl(fd, u64::from(DRM_IOCTL_SET_MASTER), 0),
        0,
        "set_master_again"
    );
    Ok(())
}

/// GFX-2: 按候选 fourcc 依次尝试 `ADDFB2`, 返回首个成功的 `(fb_id, fourcc)`.
fn drm_addfb2_any(
    fd: i32,
    width: u32,
    height: u32,
    bpp: u32,
    handle: u32,
    pitch: u32,
) -> Option<(u32, u32)> {
    use userlib::sys::drm::{DRM_IOCTL_MODE_ADDFB2, DrmModeFbCmd2};
    use userlib::sys::ioctl;
    for candidate in drm_fourcc_candidates(bpp) {
        let mut cmd = DrmModeFbCmd2 {
            width,
            height,
            pixel_format: *candidate,
            handles: [handle, 0, 0, 0],
            pitches: [pitch, 0, 0, 0],
            ..DrmModeFbCmd2::default()
        };
        let rc = ioctl(
            fd,
            u64::from(DRM_IOCTL_MODE_ADDFB2),
            (&raw mut cmd).cast::<u8>() as u64,
        );
        if rc == 0 && cmd.fb_id != 0 {
            return Some((cmd.fb_id, *candidate));
        }
    }
    None
}

/// GFX-2: 非 master 第二 fd 的权限隔离与关闭后句柄/fb 失效验证.
fn drm_check_nonmaster(fd: i32, width: u32, height: u32, bpp: u32) -> Result<(), ()> {
    use userlib::sys::drm::{
        DRM_IOCTL_MODE_ADDFB2, DRM_IOCTL_MODE_PAGE_FLIP, DRM_IOCTL_MODE_RMFB,
        DRM_IOCTL_MODE_SETCRTC, DRM_IOCTL_SET_MASTER, DRM_MODE_PAGE_FLIP_EVENT, DrmModeCrtc,
        DrmModeCrtcPageFlip, DrmModeFbCmd2,
    };
    use userlib::sys::ioctl;
    let fd2 = fs_open(b"/dev/dri/card0\0", O_RDWR, 0);
    drm_need!(fd2 >= 0, "open2");
    drm_rc_eq!(
        ioctl(fd2, u64::from(DRM_IOCTL_SET_MASTER), 0),
        -13,
        "set_master_conflict"
    );
    let Some((handle2, pitch2, size2)) = drm_make_dumb(fd2, width, height, bpp, "dumb_nonmaster")
    else {
        return Err(());
    };
    let aligned2 = size2.div_ceil(4096) * 4096;
    let Some((_addr2, _)) = drm_map_dumb(fd2, handle2, aligned2, "map_nonmaster") else {
        return Err(());
    };
    let fb2 = drm_addfb2_any(fd2, width, height, bpp, handle2, pitch2);
    drm_need!(fb2.is_some(), "addfb2_nonmaster");
    let Some((fb2_id, _)) = fb2 else {
        return Err(());
    };
    let mut conn_id = [1u32; 1];
    let mut sc2 = DrmModeCrtc {
        set_connectors_ptr: conn_id.as_mut_ptr() as u64,
        count_connectors: 1,
        crtc_id: 1,
        fb_id: fb2_id,
        mode_valid: 1,
        ..DrmModeCrtc::default()
    };
    drm_rc_eq!(
        ioctl(
            fd2,
            u64::from(DRM_IOCTL_MODE_SETCRTC),
            (&raw mut sc2).cast::<u8>() as u64
        ),
        -13,
        "setcrtc_nonmaster"
    );
    let mut pf_nonmaster = DrmModeCrtcPageFlip {
        crtc_id: 1,
        fb_id: fb2_id,
        flags: DRM_MODE_PAGE_FLIP_EVENT,
        reserved: 0,
        user_data: 1,
    };
    drm_rc_eq!(
        ioctl(
            fd2,
            u64::from(DRM_IOCTL_MODE_PAGE_FLIP),
            (&raw mut pf_nonmaster).cast::<u8>() as u64
        ),
        -13,
        "pageflip_nonmaster"
    );
    drm_rc_eq!(fs_close(fd2), 0, "close2");
    drm_rc_eq!(
        drm_map_dumb_expect_err(fd, handle2),
        -22,
        "handle_after_close"
    );
    let mut old_fb2 = fb2_id;
    drm_rc_eq!(
        ioctl(
            fd,
            u64::from(DRM_IOCTL_MODE_RMFB),
            (&raw mut old_fb2).cast::<u8>() as u64
        ),
        -22,
        "fb_after_close"
    );
    let mut stale_addfb = DrmModeFbCmd2 {
        width,
        height,
        pixel_format: drm_fourcc_candidates(bpp)[0],
        handles: [handle2, 0, 0, 0],
        pitches: [pitch2, 0, 0, 0],
        ..DrmModeFbCmd2::default()
    };
    drm_rc_eq!(
        ioctl(
            fd,
            u64::from(DRM_IOCTL_MODE_ADDFB2),
            (&raw mut stale_addfb).cast::<u8>() as u64
        ),
        -22,
        "addfb2_stale_handle"
    );
    Ok(())
}

/// GFX-2: 创建帧 A (ADDFB2) 并填红色像素.
fn drm_create_frame_a(
    fd: i32,
    width: u32,
    height: u32,
    bpp: u32,
) -> Result<(u32, u32, u32, u32), ()> {
    let Some((handle_a, pitch_a, size_a)) = drm_make_dumb(fd, width, height, bpp, "dumb_a") else {
        return Err(());
    };
    let aligned_a = size_a.div_ceil(4096) * 4096;
    let Some((addr_a, _)) = drm_map_dumb(fd, handle_a, aligned_a, "map_a") else {
        return Err(());
    };
    let fb_a = drm_addfb2_any(fd, width, height, bpp, handle_a, pitch_a);
    drm_need!(fb_a.is_some(), "addfb2_a");
    let Some((fb_a, chosen_fourcc)) = fb_a else {
        return Err(());
    };
    drm_need!(chosen_fourcc != 0, "addfb2_a_format");
    let (red_px, pixlen) = drm_solid_pixel(bpp, chosen_fourcc, (0xFF, 0, 0));
    drm_need!(pixlen != 0, "pixel_layout_a");
    drm_fill(addr_a, width, height, pitch_a, red_px, pixlen);
    Ok((handle_a, pitch_a, fb_a, chosen_fourcc))
}

/// GFX-2: 创建帧 B (旧式 ADDFB) 并填绿色像素.
fn drm_create_frame_b(
    fd: i32,
    width: u32,
    height: u32,
    bpp: u32,
    fourcc: u32,
) -> Result<(u32, u32), ()> {
    use userlib::sys::drm::{DRM_IOCTL_MODE_ADDFB, DrmModeFbCmd};
    use userlib::sys::ioctl;
    let Some((handle_b, pitch_b, size_b)) = drm_make_dumb(fd, width, height, bpp, "dumb_b") else {
        return Err(());
    };
    let aligned_b = size_b.div_ceil(4096) * 4096;
    let Some((addr_b, _)) = drm_map_dumb(fd, handle_b, aligned_b, "map_b") else {
        return Err(());
    };
    let (green_px, pixlen_b) = drm_solid_pixel(bpp, fourcc, (0, 0xFF, 0));
    let (_, pixlen_a) = drm_solid_pixel(bpp, fourcc, (0xFF, 0, 0));
    drm_need!(pixlen_b == pixlen_a, "pixel_layout_b");
    drm_fill(addr_b, width, height, pitch_b, green_px, pixlen_b);
    let legacy_depth = if bpp == 32 { 24 } else { bpp };
    let mut cmd = DrmModeFbCmd {
        width,
        height,
        pitch: pitch_b,
        bpp,
        depth: legacy_depth,
        handle: handle_b,
        ..DrmModeFbCmd::default()
    };
    drm_rc_eq!(
        ioctl(
            fd,
            u64::from(DRM_IOCTL_MODE_ADDFB),
            (&raw mut cmd).cast::<u8>() as u64
        ),
        0,
        "addfb_b"
    );
    drm_need!(cmd.fb_id != 0, "addfb_b_id");
    Ok((handle_b, cmd.fb_id))
}

/// GFX-2: 以帧 A `SETCRTC` 上屏、回读 CRTC 并等待截图窗口.
fn drm_setcrtc_a(fd: i32, fb_a: u32, mode: userlib::sys::drm::DrmModeModeinfo) -> Result<(), ()> {
    use userlib::sys::drm::{DRM_IOCTL_MODE_GETCRTC, DRM_IOCTL_MODE_SETCRTC, DrmModeCrtc};
    use userlib::sys::ioctl;
    let mut conn_id = [1u32; 1];
    let mut sc = DrmModeCrtc {
        set_connectors_ptr: conn_id.as_mut_ptr() as u64,
        count_connectors: 1,
        crtc_id: 1,
        fb_id: fb_a,
        mode_valid: 1,
        mode,
        ..DrmModeCrtc::default()
    };
    drm_rc_eq!(
        ioctl(
            fd,
            u64::from(DRM_IOCTL_MODE_SETCRTC),
            (&raw mut sc).cast::<u8>() as u64
        ),
        0,
        "setcrtc_a"
    );
    let mut got = DrmModeCrtc {
        crtc_id: 1,
        ..DrmModeCrtc::default()
    };
    drm_rc_eq!(
        ioctl(
            fd,
            u64::from(DRM_IOCTL_MODE_GETCRTC),
            (&raw mut got).cast::<u8>() as u64
        ),
        0,
        "getcrtc_after_a"
    );
    drm_need!(got.fb_id == fb_a, "getcrtc_after_a_fb");
    println("[DRM] frame-a-ready");
    // 900ms×2: 避免 tv_nsec 越过 1s 的非法值, 给宿主机 screendump 留窗口.
    delay_ms(900);
    delay_ms(900);
    Ok(())
}

/// GFX-2: 等待 `PAGE_FLIP` completion 事件并校验各字段.
fn drm_wait_flip_event(fd: i32, user_data: u64) -> Result<(), ()> {
    use userlib::sys::drm::DRM_EVENT_FLIP_COMPLETE;
    let mut pollfd = [PollFd {
        fd,
        events: POLLIN,
        revents: 0,
    }];
    let pr = poll(&mut pollfd, 0);
    drm_need!(pr >= 1 && (pollfd[0].revents & POLLIN) != 0, "poll_event");
    let mut evbuf = [0u8; 32];
    let ev_len = fs_read(fd, &mut evbuf);
    drm_need!(ev_len == 32, "read_event_len");
    let ev_type = u32::from_le_bytes([evbuf[0], evbuf[1], evbuf[2], evbuf[3]]);
    let ev_size = u32::from_le_bytes([evbuf[4], evbuf[5], evbuf[6], evbuf[7]]);
    let ev_ud = u64::from_le_bytes([
        evbuf[8], evbuf[9], evbuf[10], evbuf[11], evbuf[12], evbuf[13], evbuf[14], evbuf[15],
    ]);
    let event_sequence = u32::from_le_bytes([evbuf[24], evbuf[25], evbuf[26], evbuf[27]]);
    let ev_crtc = u32::from_le_bytes([evbuf[28], evbuf[29], evbuf[30], evbuf[31]]);
    drm_need!(
        ev_type == DRM_EVENT_FLIP_COMPLETE
            && ev_size == 32
            && ev_ud == user_data
            && event_sequence > 0
            && ev_crtc == 1,
        "event_fields"
    );
    Ok(())
}

/// GFX-2: 以帧 B `PAGE_FLIP` 切帧、等待事件、回读 CRTC 并等待截图窗口.
fn drm_pageflip_b(fd: i32, fb_b: u32) -> Result<(), ()> {
    use userlib::sys::drm::{
        DRM_IOCTL_MODE_GETCRTC, DRM_IOCTL_MODE_PAGE_FLIP, DRM_MODE_PAGE_FLIP_EVENT, DrmModeCrtc,
        DrmModeCrtcPageFlip,
    };
    use userlib::sys::ioctl;
    let user_data: u64 = 0x1122_3344_5566_7788;
    let mut pf = DrmModeCrtcPageFlip {
        crtc_id: 1,
        fb_id: fb_b,
        flags: DRM_MODE_PAGE_FLIP_EVENT,
        reserved: 0,
        user_data,
    };
    drm_rc_eq!(
        ioctl(
            fd,
            u64::from(DRM_IOCTL_MODE_PAGE_FLIP),
            (&raw mut pf).cast::<u8>() as u64
        ),
        0,
        "pageflip_b"
    );
    drm_wait_flip_event(fd, user_data)?;
    println("[DRM] frame-b-ready");
    delay_ms(900);
    delay_ms(900);
    let mut got = DrmModeCrtc {
        crtc_id: 1,
        ..DrmModeCrtc::default()
    };
    drm_rc_eq!(
        ioctl(
            fd,
            u64::from(DRM_IOCTL_MODE_GETCRTC),
            (&raw mut got).cast::<u8>() as u64
        ),
        0,
        "getcrtc_after_b"
    );
    drm_need!(got.fb_id == fb_b, "getcrtc_after_b_fb");
    Ok(())
}

/// GFX-2/3: 负控制之一 — 短读、`WAIT_VBLANK` 非法请求、未知 ioctl 与非法 flip 标志.
fn drm_check_negative_basic(fd: i32, fb_b: u32, kms: bool) -> Result<(), ()> {
    use userlib::sys::drm::{
        DRM_IOCTL_MODE_PAGE_FLIP, DRM_IOCTL_WAIT_VBLANK, DRM_MODE_PAGE_FLIP_ASYNC,
        DRM_MODE_PAGE_FLIP_EVENT, DRM_VBLANK_RELATIVE, DrmModeCrtcPageFlip, DrmWaitVblank,
    };
    use userlib::sys::ioctl;
    let mut short = [0u8; 8];
    drm_rc_eq!(fs_read(fd, &mut short), -22, "read_short");
    if kms {
        // 非法标志位 / 绝对 sequence==0 / 超过单次等待上限均拒绝.
        let mut bad_flags = DrmWaitVblank {
            type_: 0x2,
            sequence: 1,
            ..DrmWaitVblank::default()
        };
        drm_rc_eq!(
            ioctl(
                fd,
                u64::from(DRM_IOCTL_WAIT_VBLANK),
                (&raw mut bad_flags).cast::<u8>() as u64
            ),
            -22,
            "vblank_bad_flags"
        );
        let mut abs_zero = DrmWaitVblank::default();
        drm_rc_eq!(
            ioctl(
                fd,
                u64::from(DRM_IOCTL_WAIT_VBLANK),
                (&raw mut abs_zero).cast::<u8>() as u64
            ),
            -22,
            "vblank_abs_zero"
        );
        let mut too_many = DrmWaitVblank {
            type_: DRM_VBLANK_RELATIVE,
            sequence: 1001,
            ..DrmWaitVblank::default()
        };
        drm_rc_eq!(
            ioctl(
                fd,
                u64::from(DRM_IOCTL_WAIT_VBLANK),
                (&raw mut too_many).cast::<u8>() as u64
            ),
            -22,
            "vblank_too_many"
        );
    } else {
        let mut wv = DrmWaitVblank::default();
        drm_rc_eq!(
            ioctl(
                fd,
                u64::from(DRM_IOCTL_WAIT_VBLANK),
                (&raw mut wv).cast::<u8>() as u64
            ),
            -22,
            "wait_vblank_unsupported"
        );
    }
    // type='d' (bits 8..15 = 0x64) 的未知 DRM ioctl 必须回落 ENOTTY.
    drm_rc_eq!(ioctl(fd, 0x0000_64ff, 0), -25, "unknown_ioctl");
    let mut pf_async = DrmModeCrtcPageFlip {
        crtc_id: 1,
        fb_id: fb_b,
        flags: DRM_MODE_PAGE_FLIP_ASYNC,
        reserved: 0,
        user_data: 2,
    };
    drm_rc_eq!(
        ioctl(
            fd,
            u64::from(DRM_IOCTL_MODE_PAGE_FLIP),
            (&raw mut pf_async).cast::<u8>() as u64
        ),
        -22,
        "pageflip_async_reject"
    );
    let mut pf_zero = DrmModeCrtcPageFlip {
        crtc_id: 1,
        fb_id: 0,
        flags: DRM_MODE_PAGE_FLIP_EVENT,
        reserved: 0,
        user_data: 3,
    };
    drm_rc_eq!(
        ioctl(
            fd,
            u64::from(DRM_IOCTL_MODE_PAGE_FLIP),
            (&raw mut pf_zero).cast::<u8>() as u64
        ),
        -22,
        "pageflip_zero_fb"
    );
    Ok(())
}

/// GFX-2: 负控制之二 — 非法 fourcc、非法 bpp 与未知 `fb_id`.
fn drm_check_negative_ids(
    fd: i32,
    width: u32,
    height: u32,
    handle_a: u32,
    pitch_a: u32,
) -> Result<(), ()> {
    use userlib::sys::drm::{
        DRM_IOCTL_MODE_ADDFB2, DRM_IOCTL_MODE_CREATE_DUMB, DRM_IOCTL_MODE_RMFB, DrmModeCreateDumb,
        DrmModeFbCmd2,
    };
    use userlib::sys::ioctl;
    let mut bad_fmt = DrmModeFbCmd2 {
        width,
        height,
        pixel_format: 0x1234_5678,
        handles: [handle_a, 0, 0, 0],
        pitches: [pitch_a, 0, 0, 0],
        ..DrmModeFbCmd2::default()
    };
    drm_rc_eq!(
        ioctl(
            fd,
            u64::from(DRM_IOCTL_MODE_ADDFB2),
            (&raw mut bad_fmt).cast::<u8>() as u64
        ),
        -22,
        "addfb2_bad_format"
    );
    let mut bad_bpp = DrmModeCreateDumb {
        width,
        height,
        bpp: 7,
        ..DrmModeCreateDumb::default()
    };
    drm_rc_eq!(
        ioctl(
            fd,
            u64::from(DRM_IOCTL_MODE_CREATE_DUMB),
            (&raw mut bad_bpp).cast::<u8>() as u64
        ),
        -22,
        "dumb_bad_bpp"
    );
    let mut bad_fbid = 0xFFFFu32;
    drm_rc_eq!(
        ioctl(
            fd,
            u64::from(DRM_IOCTL_MODE_RMFB),
            (&raw mut bad_fbid).cast::<u8>() as u64
        ),
        -22,
        "rmfb_unknown"
    );
    Ok(())
}

/// GFX-2: 删除非活动/活动 fb 与 dumb buffer 的生命周期验证.
fn drm_check_rmfb_lifecycle(
    fd: i32,
    fb_a: u32,
    fb_b: u32,
    handle_a: u32,
    handle_b: u32,
) -> Result<(), ()> {
    use userlib::sys::drm::{
        DRM_IOCTL_MODE_DESTROY_DUMB, DRM_IOCTL_MODE_GETCRTC, DRM_IOCTL_MODE_PAGE_FLIP,
        DRM_IOCTL_MODE_RMFB, DRM_MODE_PAGE_FLIP_EVENT, DrmModeCrtc, DrmModeCrtcPageFlip,
        DrmModeDestroyDumb,
    };
    use userlib::sys::ioctl;
    let mut rm_a = fb_a;
    drm_rc_eq!(
        ioctl(
            fd,
            u64::from(DRM_IOCTL_MODE_RMFB),
            (&raw mut rm_a).cast::<u8>() as u64
        ),
        0,
        "rmfb_a"
    );
    let mut pf_removed = DrmModeCrtcPageFlip {
        crtc_id: 1,
        fb_id: fb_a,
        flags: DRM_MODE_PAGE_FLIP_EVENT,
        reserved: 0,
        user_data: 4,
    };
    drm_rc_eq!(
        ioctl(
            fd,
            u64::from(DRM_IOCTL_MODE_PAGE_FLIP),
            (&raw mut pf_removed).cast::<u8>() as u64
        ),
        -22,
        "flip_removed_fb"
    );
    let mut rm_b = fb_b;
    drm_rc_eq!(
        ioctl(
            fd,
            u64::from(DRM_IOCTL_MODE_RMFB),
            (&raw mut rm_b).cast::<u8>() as u64
        ),
        0,
        "rmfb_b"
    );
    let mut got_zero = DrmModeCrtc {
        crtc_id: 1,
        ..DrmModeCrtc::default()
    };
    drm_rc_eq!(
        ioctl(
            fd,
            u64::from(DRM_IOCTL_MODE_GETCRTC),
            (&raw mut got_zero).cast::<u8>() as u64
        ),
        0,
        "getcrtc_after_rmfb"
    );
    drm_need!(got_zero.fb_id == 0, "getcrtc_after_rmfb_fb");
    let mut destroy_b = DrmModeDestroyDumb { handle: handle_b };
    drm_rc_eq!(
        ioctl(
            fd,
            u64::from(DRM_IOCTL_MODE_DESTROY_DUMB),
            (&raw mut destroy_b).cast::<u8>() as u64
        ),
        0,
        "destroy_b"
    );
    drm_rc_eq!(
        ioctl(
            fd,
            u64::from(DRM_IOCTL_MODE_DESTROY_DUMB),
            (&raw mut destroy_b).cast::<u8>() as u64
        ),
        -22,
        "destroy_b_again"
    );
    drm_rc_eq!(drm_destroy_dumb(fd, handle_a), 0, "destroy_a");
    Ok(())
}

/// GFX-2: `DROP_MASTER`、关闭 fd 自动释放与重新取 master 验证.
fn drm_drop_and_auto_release(fd: i32) -> Result<(), ()> {
    use userlib::sys::drm::{
        DRM_IOCTL_DROP_MASTER, DRM_IOCTL_MODE_GETRESOURCES, DRM_IOCTL_MODE_SETCRTC,
        DRM_IOCTL_SET_MASTER, DrmModeCardRes, DrmModeCrtc,
    };
    use userlib::sys::ioctl;
    drm_rc_eq!(
        ioctl(fd, u64::from(DRM_IOCTL_DROP_MASTER), 0),
        0,
        "drop_master"
    );
    drm_rc_eq!(
        ioctl(fd, u64::from(DRM_IOCTL_DROP_MASTER), 0),
        -22,
        "drop_master_again"
    );
    let mut conn_id = [1u32; 1];
    let mut sc_after_drop = DrmModeCrtc {
        set_connectors_ptr: conn_id.as_mut_ptr() as u64,
        count_connectors: 1,
        crtc_id: 1,
        fb_id: 0,
        ..DrmModeCrtc::default()
    };
    drm_rc_eq!(
        ioctl(
            fd,
            u64::from(DRM_IOCTL_MODE_SETCRTC),
            (&raw mut sc_after_drop).cast::<u8>() as u64
        ),
        -13,
        "setcrtc_after_drop"
    );
    drm_rc_eq!(fs_close(fd), 0, "close");
    let fd3 = fs_open(b"/dev/dri/card0\0", O_RDWR, 0);
    drm_need!(fd3 >= 0, "open3");
    drm_rc_eq!(
        ioctl(fd3, u64::from(DRM_IOCTL_SET_MASTER), 0),
        0,
        "set_master_after_close"
    );
    let mut res3 = DrmModeCardRes::default();
    drm_rc_eq!(
        ioctl(
            fd3,
            u64::from(DRM_IOCTL_MODE_GETRESOURCES),
            (&raw mut res3).cast::<u8>() as u64
        ),
        0,
        "resources_after_close"
    );
    drm_need!(res3.count_fbs == 0, "resources_after_close_fbs");
    drm_rc_eq!(fs_close(fd3), 0, "close3_auto_master");
    let fd4 = fs_open(b"/dev/dri/card0\0", O_RDWR, 0);
    drm_need!(fd4 >= 0, "open4");
    drm_rc_eq!(
        ioctl(fd4, u64::from(DRM_IOCTL_SET_MASTER), 0),
        0,
        "set_master_after_auto_release"
    );
    drm_rc_eq!(ioctl(fd4, u64::from(DRM_IOCTL_DROP_MASTER), 0), 0, "drop4");
    drm_rc_eq!(fs_close(fd4), 0, "close4");
    println("[DRM] PASS: version+cap+resources+master+setcrtc+pageflip+event+cleanup");
    Ok(())
}

/// GFX-2/3 探针主流程: 依次执行各段校验, 任一步失败即打印 `[DRM] FAIL step=...`.
fn drm_probe_inner() -> Result<(), ()> {
    let fd = drm_open_card()?;
    drm_check_version(fd)?;
    let bpp = drm_check_caps(fd)?;
    drm_check_resources(fd)?;
    let reported_modes = drm_check_encoder_connector(fd)?;
    let (modes, mode_count) = drm_query_modes(fd)?;
    drm_need!(
        usize::try_from(reported_modes).unwrap_or(0) == mode_count,
        "mode_count_match"
    );
    let mode = modes[0];
    let width = u32::from(mode.hdisplay);
    let height = u32::from(mode.vdisplay);
    let kms = mode_count == 3;
    if !kms {
        drm_need!(mode_count == 1, "mode_count_single");
    }
    drm_check_crtc(fd, mode)?;
    drm_acquire_master(fd)?;
    drm_check_nonmaster(fd, width, height, bpp)?;
    let (handle_a, pitch_a, fb_a, chosen_fourcc) = drm_create_frame_a(fd, width, height, bpp)?;
    let (handle_b, fb_b) = drm_create_frame_b(fd, width, height, bpp, chosen_fourcc)?;
    drm_setcrtc_a(fd, fb_a, mode)?;
    drm_pageflip_b(fd, fb_b)?;
    if kms {
        drm_kms_extra(fd, &modes, mode_count, bpp, fb_b)?;
    }
    drm_check_negative_basic(fd, fb_b, kms)?;
    drm_check_negative_ids(fd, width, height, handle_a, pitch_a)?;
    drm_check_rmfb_lifecycle(fd, fb_a, fb_b, handle_a, handle_b)?;
    drm_drop_and_auto_release(fd)?;
    Ok(())
}

/// GFX-2/3: `/dev/dri/card0` legacy DRM/KMS 全链路探针 (x86 Bochs KMS / 双架构 simpledrm).
fn drm_probe(enabled: bool) {
    if !enabled {
        return;
    }
    let _ = drm_probe_inner();
}

/// GFX-2: 校验某 handle 在 `MAP_DUMB` 中已失效 (期望返回 `-22`).
fn drm_map_dumb_expect_err(fd: i32, handle: u32) -> i32 {
    use userlib::sys::drm::{DRM_IOCTL_MODE_MAP_DUMB, DrmModeMapDumb};
    let mut req = DrmModeMapDumb {
        handle,
        ..DrmModeMapDumb::default()
    };
    userlib::sys::ioctl(
        fd,
        u64::from(DRM_IOCTL_MODE_MAP_DUMB),
        (&raw mut req).cast::<u8>() as u64,
    )
}

/// GFX-2: 销毁指定 handle 的 dumb buffer (负控制期望 `-22`).
fn drm_destroy_dumb(fd: i32, handle: u32) -> i32 {
    use userlib::sys::drm::{DRM_IOCTL_MODE_DESTROY_DUMB, DrmModeDestroyDumb};
    let mut req = DrmModeDestroyDumb { handle };
    userlib::sys::ioctl(
        fd,
        u64::from(DRM_IOCTL_MODE_DESTROY_DUMB),
        (&raw mut req).cast::<u8>() as u64,
    )
}

/// GFX-1 aarch64: 校验 virtio-input 键盘 ioctl 子集与负控制.
#[cfg(target_arch = "aarch64")]
fn virtio_evdev_ioctl_ok(fd: i32) -> bool {
    use userlib::sys::evdev::{
        EV_KEY, EVDEV_VERSION, EVIOCGID, EVIOCGVERSION, InputId, KEY_A, eviocgbits, eviocgname,
    };
    use userlib::sys::ioctl;
    let mut version: i32 = 0;
    let rc_v = ioctl(
        fd,
        u64::from(EVIOCGVERSION),
        (&raw mut version).cast::<u8>() as u64,
    );
    let mut id = InputId::default();
    let rc_id = ioctl(fd, u64::from(EVIOCGID), (&raw mut id).cast::<u8>() as u64);
    let mut name = [0u8; 64];
    let rc_n = ioctl(fd, u64::from(eviocgname(64)), name.as_mut_ptr() as u64);
    let name_ok = rc_n > 0 && name.len() >= 22 && &name[..22] == b"edgine-virtio-keyboard";
    let mut types = [0u8; 8];
    let rc_types = ioctl(fd, u64::from(eviocgbits(0, 8)), types.as_mut_ptr() as u64);
    let types_ok = rc_types == 8 && (types[0] & 0x03) == 0x03;
    let mut keys = [0u8; 64];
    let rc_k = ioctl(
        fd,
        u64::from(eviocgbits(u32::from(EV_KEY), 64)),
        keys.as_mut_ptr() as u64,
    );
    let keys_ok = rc_k == 64 && evdev_bit_set(&keys, KEY_A);
    let bad_ok = ioctl(fd, 0xDEAD_BEEF, 1) == -25;
    rc_v == 0
        && version == EVDEV_VERSION
        && rc_id == 0
        && id.bustype == 0x06
        && name_ok
        && types_ok
        && keys_ok
        && bad_ok
}

/// GFX-1 aarch64 `virtio-input` 键盘探针 (仅测试载荷注入 `input-evdev` 标记时运行).
///
/// 覆盖 `/dev/input/event0` 的 ioctl 子集、未知 ioctl `-ENOTTY`、小缓冲 read
/// `-EINVAL`、不存在节点 `-ENOENT`, 以及阻塞 read 经 GIC SPI → evdev 队列 →
/// `wake_token` 收到 `KEY_A` 按下/释放与两次 `SYN_REPORT`。
#[cfg(target_arch = "aarch64")]
fn virtio_evdev_probe(enabled: bool) {
    use userlib::sys::evdev::{EV_KEY, EV_SYN, InputEvent, KEY_A, SYN_REPORT};

    if !enabled {
        return;
    }

    let fd = fs_open(b"/dev/input/event0\0", O_RDONLY, 0);
    if fd < 0 {
        println("[EVDEV] FAIL: aarch64 open event0 failed");
        return;
    }
    let ioctl_ok = virtio_evdev_ioctl_ok(fd);
    let mut short = [0u8; 8];
    let short_ok = fs_read(fd, &mut short) == -22;
    let missing = fs_open(b"/dev/input/event9\0", O_RDONLY, 0);
    let missing_ok = missing == -2;

    println("[EVDEV] kbd-ready");
    let mut raw = [0u8; 24];
    let n = fs_read(fd, &mut raw);
    let mut press = false;
    let mut release = false;
    let mut syns = 0i32;
    if n == 24
        && let Some(ev) = InputEvent::decode(&raw)
    {
        if ev.ev_type == EV_KEY && ev.code == KEY_A && ev.value == 1 {
            press = true;
        }
        if ev.ev_type == EV_SYN && ev.code == SYN_REPORT {
            syns += 1;
        }
    }
    let mut steps = 0;
    while !(press && release && syns >= 2) && steps < 12 {
        steps += 1;
        let Some(ev) = evdev_read_one(fd, 5000) else {
            break;
        };
        if ev.ev_type == EV_KEY && ev.code == KEY_A {
            if ev.value == 1 {
                press = true;
            } else if ev.value == 0 {
                release = true;
            }
        }
        if ev.ev_type == EV_SYN && ev.code == SYN_REPORT {
            syns += 1;
        }
    }
    let _ = fs_close(fd);
    let ok = ioctl_ok && short_ok && missing_ok && press && release && syns >= 2;
    if ok {
        println("[EVDEV] PASS: virtio-input ioctl+read+poll");
    } else {
        line(|w| {
            w.s("[EVDEV] FAIL virtio: ioctl=")
                .d(i64::from(ioctl_ok))
                .s(" short=")
                .d(i64::from(short_ok))
                .s(" missing=")
                .d(i64::from(missing_ok))
                .s(" press=")
                .d(i64::from(press))
                .s(" release=")
                .d(i64::from(release))
                .s(" syn=")
                .d(i64::from(syns));
        });
    }
}
/// C2a 探针: SIGTTIN 计数 (跨 fork 由子进程递增, 单进程内存不共享也可读).
#[cfg(target_arch = "x86_64")]
static JC_TTIN_HITS: AtomicU32 = AtomicU32::new(0);

/// SIGTTIN handler: 只计数. 装 handler 是为了让后台读返回 `EINTR` 而不是
/// 默认动作 (停止) —— 停止态本批还未建模 (C2b), 见计划文档.
#[cfg(target_arch = "x86_64")]
extern "C" fn jc_ttin_handler(_signum: i32) {
    JC_TTIN_HITS.fetch_add(1, Ordering::AcqRel);
}

/// C2a: tty 作业控制端到端探针 (仅 x86_64, 仅测试载荷).
///
/// 证明链 (全部走真实 syscall/ioctl, 不经内核测试钩子):
/// 1. `open("/dev/console")` 时前台组被打开者认领 ⇒ `TIOCGPGRP` 返回自己的
///    进程组 (`getpgid(0)`), 这是 Linux `tty_open` 的初值语义;
/// 2. 子进程 `setpgid(0,0)` 另立进程组 ⇒ 相对终端成为**后台**; 它读 fd 0 时
///    内核投 `SIGTTIN` 并返回 `EINTR` —— 子进程装了 handler, 所以能继续跑;
/// 3. 父进程 `TIOCSPGRP` 把前台交给子进程组 ⇒ 子进程再读就阻塞到真实按键,
///    取到字符后把前台交还父进程组再退出.
///
/// 门禁要的三行: `[JC] getfg`, `[JC] bg`, `[JC] fg`.
#[cfg(target_arch = "x86_64")]
fn jc_probe(enabled: bool) {
    const TIOCGPGRP: u64 = 0x540F;
    const TIOCSPGRP: u64 = 0x5410;
    const SIGTTIN: i32 = 21;
    const EINTR: i32 = 4;
    if !enabled {
        return;
    }

    // ── 1) 打开者已认领前台组 ──
    let mut fg: i32 = 0;
    let rc = ioctl(0, TIOCGPGRP, (&raw mut fg).cast::<u8>() as u64);
    let mine = getpgid(0);
    line(|w| {
        w.s("[JC] getfg rc=")
            .d(i64::from(rc))
            .s(" ok=")
            .d(i64::from(rc == 0 && i64::from(fg) == mine))
            .s(" pg=")
            .d(i64::from(fg))
            .s(" mine=")
            .d(mine);
    });

    // ── 2) 子进程另立进程组, 后台读 ──
    let child = fork();
    if child == 0 {
        let _ = setpgid(0, 0);
        let _ = rt_sigaction(SIGTTIN, jc_ttin_handler as *const () as u64);
        let mut buf = [0u8; 1];
        let n = fs_read(0, &mut buf);
        line(|w| {
            w.s("[JC] bg n=")
                .d(i64::from(n))
                .s(" exp=")
                .d(i64::from(-EINTR))
                .s(" sig=")
                .d(i64::from(JC_TTIN_HITS.load(Ordering::Acquire)));
        });
        // 等父进程把前台交过来 (它要睡 300 ms). 仍处后台时每次读都吃 SIGTTIN,
        // 故按 200 ms 重试; 一旦轮到前台, 读就会阻塞到 monitor 送键为止.
        let mut n2 = n;
        let mut tries = 0u8;
        while tries < 10 {
            let nap = Timespec {
                tv_sec: 0,
                tv_nsec: 200_000_000,
            };
            let _ = nanosleep(&nap);
            n2 = fs_read(0, &mut buf);
            if i64::from(n2) != -i64::from(EINTR) {
                break;
            }
            tries += 1;
        }
        line(|w| {
            w.s("[JC] fg n2=").d(i64::from(n2));
            if n2 == 1 {
                w.s(" ch=").c(buf[0]);
            }
        });
        // 交还前台: 此时自己仍是前台组, 允许 (后台组会吃 SIGTTOU).
        let mut back: i32 = 0;
        if let Ok(pg) = i32::try_from(mine) {
            back = pg;
        }
        let _ = ioctl(0, TIOCSPGRP, (&raw const back).cast::<u8>() as u64);
        proc_exit(0);
    }
    // fork 失败时返回的是负错误码经无符号回绕的巨大值: 判据是 `> i32::MAX`.
    if child > u64::from(i32::MAX.cast_unsigned()) {
        print("[JC] FAIL: fork rc=");
        print_dec(i64::try_from(child).unwrap_or(-1));
        print_char(b'\n');
        return;
    }

    // 让子进程先撞到后台读 (它要跑 setpgid + sigaction).
    let nap = Timespec {
        tv_sec: 0,
        tv_nsec: 300_000_000,
    };
    let _ = nanosleep(&nap);

    // ── 3) 把前台交给子进程组 (子 pid 即组号) ──
    let mut child_pg: i32 = 0;
    if let Ok(pg) = i32::try_from(child) {
        child_pg = pg;
    }
    let set = ioctl(0, TIOCSPGRP, (&raw const child_pg).cast::<u8>() as u64);
    line(|w| {
        w.s("[JC] setfg rc=")
            .d(i64::from(set))
            .s(" pg=")
            .d(i64::from(child_pg));
    });

    // 收割子进程, 避免探针留下僵尸.
    let mut status: i32 = 0;
    let _ = wait_pid_status(child_pg, &mut status);
}

/// C2b2: 会话↔终端绑定 + `SIG_IGN` 放行 的端到端探针 (仅 x86_64, 仅测试载荷).
///
/// 证明链 (全部走真实 syscall/ioctl):
/// 1. fork 出的子进程 `setsid` 建新会话并成为 leader —— 探针不假设 init 的
///    pid/pgid 取值 (实测 pid=4 / pgid=5, 不是 1/1): `setsid` 的合法性只取决于
///    "调用者不是组长", fork 出的子进程满足;
/// 2. 子进程对 fd 0 (console, 绑当前 VT) 调 `TIOCSCTTY` → 该 VT 成为其会话的
///    控制终端; 同一会话再调一次 → 0 (Linux 幂等);
/// 3. `open("/dev/tty")` 绑控制终端所在 VT: `TIOCGPGRP` 读到该屏的真实前台组
///    (父组), 不是 0;
/// 4. `SIG_IGN(SIGTTIN)` 后, 后台组读非阻塞 `/dev/tty` → `EAGAIN` 而非 `EINTR`
///    (忽略即放行, 真进到读路径);
/// 5. `SIG_IGN(SIGTTOU)` 后, 后台组 `TIOCSPGRP` 改前台 → 0 (忽略即放行);
/// 6. 自己已是前台, 对**父会话**的组 `TIOCSPGRP` → `ESRCH` (会话校验生效);
/// 7. 孙进程另立会话后对同一终端 `TIOCSCTTY` → `EPERM` (终端侧归属, 不抢占).
#[cfg(target_arch = "x86_64")]
fn ct_probe(enabled: bool) {
    const TIOCSCTTY: u64 = 0x540E;
    const TIOCGPGRP: u64 = 0x540F;
    const TIOCSPGRP: u64 = 0x5410;
    const SIGTTIN: i32 = 21;
    const SIGTTOU: i32 = 22;
    const SIG_IGN: u64 = 1;
    const ESRCH: i32 = 3;
    if !enabled {
        return;
    }

    // 父组必须在 fork 前取: 子进程 setsid 之后 `getpgid(0)` 已是它自己的新组.
    let parent_pg = getpgid(0);
    let child = fork();
    if child == 0 {
        // ── 1) 子进程另立会话 (它不是组长, setsid 允许) ──
        let sid = setsid();
        line(|w| {
            w.s("[CT] setsid sid=")
                .d(sid)
                .s(" ok=")
                .d(i64::from(sid > 0 && sid == getpid().cast_signed()));
        });

        // ── 2) 把 fd 0 的终端认作控制终端; 同会话重复调用是幂等成功 ──
        let ctty = ioctl(0, TIOCSCTTY, 0);
        line(|w| {
            w.s("[CT] ctty rc=")
                .d(i64::from(ctty))
                .s(" ok=")
                .d(i64::from(ctty == 0));
        });

        let again = ioctl(0, TIOCSCTTY, 0);
        line(|w| {
            w.s("[CT] ctty2 rc=")
                .d(i64::from(again))
                .s(" ok=")
                .d(i64::from(again == 0));
        });

        // ── 3) /dev/tty 应绑控制终端那块屏: 读到的是父组 (此刻的前台组) ──
        let fd = fs_open(b"/dev/tty\0", O_RDONLY | O_NONBLOCK, 0);
        let mut fg: i32 = 0;
        let got = if fd >= 0 {
            ioctl(fd, TIOCGPGRP, (&raw mut fg).cast::<u8>() as u64)
        } else {
            -1
        };
        line(|w| {
            w.s("[CT] ttyfg fd=")
                .d(i64::from(fd))
                .s(" rc=")
                .d(i64::from(got))
                .s(" fg=")
                .d(i64::from(fg))
                .s(" pg=")
                .d(parent_pg)
                .s(" ok=")
                .d(i64::from(fd >= 0 && got == 0 && i64::from(fg) == parent_pg));
        });

        // ── 4) SIGTTIN 被忽略: 后台读放行到读路径, 空环 + 非阻塞 ⇒ EAGAIN ──
        let _ = rt_sigaction(SIGTTIN, SIG_IGN);
        let mut byte = [0u8; 1];
        let n = if fd >= 0 { fs_read(fd, &mut byte) } else { -1 };
        line(|w| {
            w.s("[CT] ttin n=")
                .d(i64::from(n))
                .s(" ok=")
                .d(i64::from(n == -EAGAIN));
        });

        // ── 5) SIGTTOU 被忽略: 后台组改前台成功 ──
        let _ = rt_sigaction(SIGTTOU, SIG_IGN);
        let mine = getpgid(0);
        let mut me: i32 = 0;
        if let Ok(pg) = i32::try_from(mine) {
            me = pg;
        }
        let set = ioctl(0, TIOCSPGRP, (&raw const me).cast::<u8>() as u64);
        line(|w| {
            w.s("[CT] ttou rc=")
                .d(i64::from(set))
                .s(" ok=")
                .d(i64::from(set == 0));
        });

        // ── 6) 跨会话: 父组 (sid 0) 不属于本会话 ⇒ ESRCH ──
        let mut parent_group: i32 = 0;
        if let Ok(pg) = i32::try_from(parent_pg) {
            parent_group = pg;
        }
        let cross = ioctl(0, TIOCSPGRP, (&raw const parent_group).cast::<u8>() as u64);
        line(|w| {
            w.s("[CT] xsess rc=")
                .d(i64::from(cross))
                .s(" ok=")
                .d(i64::from(cross == -ESRCH));
        });

        // ── 7) 孙进程另立会话, 抢同一终端 ⇒ EPERM (终端侧已有主) ──
        ct_probe_contested_terminal();
        proc_exit(0);
    }
    if child > u64::from(i32::MAX.cast_unsigned()) {
        print("[CT] FAIL: fork rc=");
        print_dec(i64::try_from(child).unwrap_or(-1));
        print_char(b'\n');
        return;
    }
    if let Ok(pg) = i32::try_from(child) {
        let mut status: i32 = 0;
        let _ = wait_pid_status(pg, &mut status);
    }
}

/// `ct_probe` 的第 7 步: 孙进程另立会话后抢同一终端, 必须 `EPERM`.
///
/// 拆出来是为了让 `ct_probe` 本体留在 clippy 的 100 行阈值内, 不是为复用.
#[cfg(target_arch = "x86_64")]
fn ct_probe_contested_terminal() {
    const TIOCSCTTY: u64 = 0x540E;
    const EPERM: i32 = 1;
    let grand = fork();
    if grand == 0 {
        let gsid = setsid();
        let grab = ioctl(0, TIOCSCTTY, 0);
        line(|w| {
            w.s("[CT] ctty_x sid=")
                .d(gsid)
                .s(" rc=")
                .d(i64::from(grab))
                .s(" ok=")
                .d(i64::from(gsid > 0 && grab == -EPERM));
        });
        proc_exit(0);
    }
    let pg = i32::try_from(grand).unwrap_or(-1);
    if pg > 0 {
        let mut st: i32 = 0;
        let _ = wait_pid_status(pg, &mut st);
    }
}

/// 起一个"忙转计数"子进程, 返回 (pid, 共享计数页地址).
///
/// 计数页用 `MAP_SHARED|MAP_ANONYMOUS`: fork 后父子同页, 父进程据此判断
/// 停止期间子进程是否真的没在跑. 子侧保持可抢占的忙转 —— 停止时延才有界,
/// 也不会因睡死错过 `SIGSTOP`.
#[cfg(target_arch = "x86_64")]
fn js_spawn_ticker() -> Option<(i32, u64)> {
    const PAGE_LEN: u64 = 4096;
    let shared = mmap(
        0,
        PAGE_LEN,
        PROT_READ | PROT_WRITE,
        MAP_SHARED | MAP_ANONYMOUS,
        -1,
        0,
    );
    if shared <= 0 {
        print("[JS] FAIL: mmap shared rc=");
        print_dec(shared);
        print_char(b'\n');
        return None;
    }
    let tick_addr = u64::try_from(shared).ok()?;
    // SAFETY: `tick_addr` 是刚由 mmap 返回的可读写共享页, 8 字节 u64 在页内且对齐.
    unsafe { core::ptr::write_volatile(tick_addr as *mut u64, 0) };

    let child = fork();
    if child == 0 {
        loop {
            // SAFETY: fork 后子侧同一 VA 仍指向该共享页; 父子共用同一物理页,
            // 父进程靠这里的自增判断"停止后是否还在跑".
            unsafe {
                let c = core::ptr::read_volatile(tick_addr as *const u64);
                core::ptr::write_volatile(tick_addr as *mut u64, c.wrapping_add(1));
            }
            sched_yield();
        }
    }
    if child > u64::from(i32::MAX.cast_unsigned()) {
        print("[JS] FAIL: fork rc=");
        print_dec(i64::try_from(child).unwrap_or(-1));
        print_char(b'\n');
        return None;
    }
    Some((i32::try_from(child).ok()?, tick_addr))
}

/// C2b1: 真停止态 + `WUNTRACED`/`WCONTINUED` 端到端探针 (仅 x86_64, 仅测试载荷).
///
/// 判据 (门禁逐行匹配 `[JS]`):
/// 1. `kill(SIGSTOP)` → 父 `wait4(WUNTRACED)` 取到 `r == pid` 且
///    `wstatus == (19 << 8) | 0x7f` (`WIFSTOPPED` + `WSTOPSIG`);
/// 2. 停止期间 `wait4(WNOHANG)` **不带** `WUNTRACED` 返回 0 —— 停止事件不被
///    误当作退出, 也不脱漏成 `ECHILD`;
/// 3. `kill(SIGCONT)` → `wait4(WCONTINUED)` 取到 `wstatus == 0xffff`;
/// 4. `kill(SIGKILL)` 后 `wait4` 能回收 —— 停止中的进程可终止, 不留僵尸.
///
/// `/proc/[pid]/stat` 的状态字符 `T` 不在本探针覆盖内: procfs 尚未接入 VFS
/// 注册表, 用户态 `mount("procfs")` 返回 `ENOTSUP`, 该映射由 host 形状锁钉住.
#[cfg(target_arch = "x86_64")]
fn js_probe(enabled: bool) {
    const SIGKILL: i32 = 9;
    const SIGCONT: i32 = 18;
    const SIGSTOP: i32 = 19;
    const WNOHANG: i32 = 1;
    const WUNTRACED: i32 = 2;
    const WCONTINUED: i32 = 8;
    if !enabled {
        return;
    }

    let Some((child_pid, tick_addr)) = js_spawn_ticker() else {
        print("[JS] FAIL: spawn ticker\n");
        return;
    };

    // 让子进程先上核跑起来, 保证 SIGSTOP 打在 Running 上.
    let nap = Timespec {
        tv_sec: 0,
        tv_nsec: 200_000_000,
    };
    let _ = nanosleep(&nap);

    // ── 1) SIGSTOP → WUNTRACED 观测停止 ──
    let _ = kill(child_pid, SIGSTOP);
    let mut st: i32 = 0;
    let r1 = wait_pid_options(child_pid, &mut st, WUNTRACED);
    let stop_sig = (st >> 8) & 0xff;
    let stopped_ok = r1 == i64::from(child_pid) && (st & 0xff) == 0x7f && stop_sig == SIGSTOP;
    line(|w| {
        w.s("[JS] stop r=")
            .d(r1)
            .s(" st=")
            .d(i64::from(st))
            .s(" sig=")
            .d(i64::from(stop_sig))
            .s(" ok=")
            .d(i64::from(stopped_ok));
    });

    // ── 2) 停止期间 WNOHANG 无 WUNTRACED → 0 (不误报退出) ──
    let mut st2: i32 = -1;
    let r2 = wait_pid_options(child_pid, &mut st2, WNOHANG);
    line(|w| {
        w.s("[JS] nohang r=")
            .d(r2)
            .s(" st=")
            .d(i64::from(st2))
            .s(" ok=")
            .d(i64::from(r2 == 0 && st2 == -1));
    });

    // ── 2b) 停止期间计数必须不涨 (真停止, 不是只改状态字) ──
    // SAFETY: 同上的共享页, 单写者 (子进程) 单读者 (父进程), volatile 足够.
    let before = unsafe { core::ptr::read_volatile(tick_addr as *const u64) };
    let stop_nap = Timespec {
        tv_sec: 0,
        tv_nsec: 100_000_000,
    };
    let _ = nanosleep(&stop_nap);
    // SAFETY: 同上.
    let after = unsafe { core::ptr::read_volatile(tick_addr as *const u64) };
    let frozen = before == after;
    line(|w| {
        w.s("[JS] tick before=")
            .d(i64::try_from(before).unwrap_or(-1))
            .s(" after=")
            .d(i64::try_from(after).unwrap_or(-1))
            .s(" frozen=")
            .d(i64::from(frozen));
    });

    // ── 4) SIGCONT → WCONTINUED ──
    let _ = kill(child_pid, SIGCONT);
    let mut st3: i32 = 0;
    let r3 = wait_pid_options(child_pid, &mut st3, WCONTINUED);
    let cont_ok = r3 == i64::from(child_pid) && st3 == 0xffff;
    line(|w| {
        w.s("[JS] cont r=")
            .d(r3)
            .s(" st=")
            .d(i64::from(st3))
            .s(" ok=")
            .d(i64::from(cont_ok));
    });

    // ── 5) SIGKILL 回收 ──
    let _ = kill(child_pid, SIGKILL);
    let mut st4: i32 = 0;
    let r4 = wait_pid_status(child_pid, &mut st4);
    let reap_ok = r4 == i64::from(child_pid);
    line(|w| {
        w.s("[JS] kill r=")
            .d(r4)
            .s(" st=")
            .d(i64::from(st4))
            .s(" ok=")
            .d(i64::from(reap_ok));
    });

    if stopped_ok && frozen && r2 == 0 && cont_ok && reap_ok {
        println(
            "✓ 停止态通过: SIGSTOP→WUNTRACED(19), 停止中计数不涨, SIGCONT→WCONTINUED(0xffff), 停止中可 kill",
        );
    } else {
        println("[JS] FAIL: 停止态判据不成立");
    }
}

/// VT/tty 用户态探针的常量与 `Winsize` 布局 (只被本文件的 x86_64 探针使用).
#[cfg(target_arch = "x86_64")]
mod vt_user {
    /// `VT_ACTIVATE`: 参数是目标 VT 编号 (整数, 不是用户指针).
    pub(super) const VT_ACTIVATE: u64 = 0x5606;
    /// `TIOCSCTTY`: 参数是整数标志, `0` 合法.
    pub(super) const TIOCSCTTY: u64 = 0x540E;
    /// `TIOCGWINSZ`.
    pub(super) const TIOCGWINSZ: u64 = 0x5413;
    /// `ENXIO` 的绝对值; 内核里是 `-ENXIO`.
    pub(super) const ENXIO: i32 = 6;
    pub(super) const PROBE_TTY: &[u8] = b"/dev/tty\0";
    pub(super) const PROBE_CONSOLE: &[u8] = b"/dev/console\0";
    pub(super) const CON_OUT: &[u8] = b"CONOUT-OK\n";
    pub(super) const TTY_BG: &[u8] = b"TTYBG-SECRET";

    /// `TIOCGWINSZ` 的用户侧结构 (与内核 `file_ops` 的 `Winsize` 同布局).
    #[repr(C)]
    pub(super) struct Winsize {
        pub(super) row: u16,
        pub(super) col: u16,
        pub(super) xpixel: u16,
        pub(super) ypixel: u16,
    }
}

/// `[VT-USER]` 的子进程半段: 认领 VT2 作控制终端, 再开 `/dev/tty` 走切换/写/close.
///
/// 返回退出码: `0` = 子段全部判据成立, 非 0 = 失败. 只由 [`vt_user_probe`] 在
/// fork 出的子进程里调用 —— 父进程 (init) 没有控制终端, 开不了 `/dev/tty`.
#[cfg(target_arch = "x86_64")]
fn vt_child_probe() -> i32 {
    use vt_user::{
        CON_OUT, PROBE_CONSOLE, PROBE_TTY, TIOCGWINSZ, TIOCSCTTY, TTY_BG, VT_ACTIVATE, Winsize,
    };

    let sid = setsid();
    let ct = fs_open(PROBE_CONSOLE, O_RDWR, 0);
    if sid <= 0 || ct < 0 {
        print("[VT-USER] FAIL: child setsid=");
        print_dec(sid);
        print(" console=");
        print_dec(i64::from(ct));
        print_char(b'\n');
        return 1;
    }
    let sct = ioctl(ct, TIOCSCTTY, 0);
    if sct != 0 {
        print("[VT-USER] FAIL: TIOCSCTTY rc=");
        print_dec(i64::from(sct));
        print_char(b'\n');
        return 1;
    }

    // ── 2) `/dev/tty` 只绑控制终端 (此刻 active 也是 VT2, 但路径不同) ──
    let fd2 = fs_open(PROBE_TTY, O_RDWR, 0);
    if fd2 < 0 {
        print("[VT-USER] FAIL: open tty on VT2 rc=");
        print_dec(i64::from(fd2));
        print_char(b'\n');
        return 1;
    }
    print("[VT-USER] open vt2 fd=");
    print_dec(i64::from(fd2));
    print_char(b'\n');

    // TIOCGWINSZ 必须给出**这个终端**的真实网格, 而不是 80x25 的假值.
    // 走 devfs 的 tty 绑定, 与写路径同一个 open.
    let mut ws = Winsize {
        row: 0,
        col: 0,
        xpixel: 0,
        ypixel: 0,
    };
    let geo = ioctl(fd2, TIOCGWINSZ, (&raw mut ws).cast::<u8>() as u64);
    line(|w| {
        w.s("[VT-GEO] rc=")
            .d(i64::from(geo))
            .s(" cols=")
            .d(i64::from(ws.col))
            .s(" rows=")
            .d(i64::from(ws.row));
    });

    let to_vt1 = ioctl(fd2, VT_ACTIVATE, 1);
    line(|w| {
        w.s("[VT-USER] activate(1)=").d(i64::from(to_vt1));
    });

    // 绑定写路径: fd2 绑的是 VT2, 此刻 active 已让给 VT1 ⇒ 这次写必须走
    // "只落 RAM 网格" 的后台路径, 且 `/dev/tty` 不镜像到串口. 下面用串口
    // 缺席来反证路由: 若被错当成 `/dev/console`, TTYBG 会出现在串口日志里.
    let n_tty = fs_write(fd2, TTY_BG);
    print("[VT-WR] tty-bg n=");
    print_dec(i64::from(n_tty));
    print_char(b'\n');

    // `/dev/console` 是系统控制台: 写 = 串口 + 当前 active VT (这里是 VT1).
    // CONOUT-OK 必须原样出现在串口日志里.
    let fdc = fs_open(PROBE_CONSOLE, O_RDWR, 0);
    let n_con = if fdc < 0 { fdc } else { fs_write(fdc, CON_OUT) };
    if fdc >= 0 {
        let _ = fs_close(fdc);
    }
    print("[VT-WR] console n=");
    print_dec(i64::from(n_con));
    print_char(b'\n');

    // ── 4) 归还 VT2 的两份引用: `/dev/tty` 一份, 当控制终端用的 console 一份 ──
    let close2 = fs_close(fd2);
    line(|w| {
        w.s("[VT-USER] close vt2=").d(i64::from(close2));
    });
    let close_ct = fs_close(ct);
    line(|w| {
        w.s("[VT-USER] close ct=").d(i64::from(close_ct));
    });

    let wr_ok = i64::from(n_tty) == i64::try_from(TTY_BG.len()).unwrap_or(-1)
        && i64::from(n_con) == i64::try_from(CON_OUT.len()).unwrap_or(-1)
        && geo == 0
        && ws.col > 0
        && ws.row > 0;
    if wr_ok {
        println("[VT-WR] PASS: tty->bound VT (no serial), console->serial+active VT");
    } else {
        println("[VT-WR] FAIL: bound write length mismatch");
    }
    if to_vt1 != 0 || close2 != 0 || close_ct != 0 {
        println("[VT-USER] FAIL: child activate(1)/close mismatch");
        return 1;
    }
    0
}

/// P1/C4: 真实用户态 VT/tty 探针 (仅 x86_64, 仅测试载荷).
///
/// `/dev` 由生产路径 [`dev_mount`] 挂好, 探针自身**不再挂载/卸载** —— 门禁证明
/// 的是产品启动下的 tty 可达性. 序列必须由 QEMU monitor 先按 `Ctrl+Alt+F2` 建出
/// 并激活 VT2:
/// 0. init 自己**没有**控制终端 ⇒ `open("/dev/tty")` 必须 `ENXIO` (Linux
///    `tty_open` 语义; C2b2 的"回退 active"在 C4 撤销);
/// 1. fork 子进程, `setsid` 另立会话 → `open("/dev/console")` 绑 active VT2 →
///    `TIOCSCTTY` 认作控制终端 ([`vt_child_probe`]);
/// 2. 子进程 `open("/dev/tty")` 绑 VT2 —— 这次走的是控制终端路径, **不是**
///    回退 active 的副作用;
/// 3. `VT_ACTIVATE(1)` 切回 VT1, 对 fd2 的写只落 VT2 网格 (串口无泄漏);
/// 4. close 归还 VT2 引用, 子进程退出 (leader 退出挂断: 清前台组 + 释放控制终端);
///    引用归零且非 active ⇒ 槽位被回收;
/// 5. 父进程在 fd 0 (console 绑 VT1) 上 `VT_ACTIVATE(2)` 必须返回 `ENXIO`.
///
/// 若第 4 步没有回收, 第 5 步会成功切到 VT2 (rc=0), 探针 FAIL.
#[cfg(target_arch = "x86_64")]
fn vt_user_probe(enabled: bool) {
    use vt_user::{ENXIO, PROBE_TTY, VT_ACTIVATE};

    if !enabled {
        return;
    }

    // ── 0) 无控制终端: `/dev/tty` 必须 `ENXIO` ──
    let no_ct = fs_open(PROBE_TTY, O_RDWR, 0);
    line(|w| {
        w.s("[VT-USER] no-ct open=")
            .d(i64::from(no_ct))
            .s(" (expect ")
            .d(i64::from(-ENXIO))
            .s(")");
    });
    if no_ct >= 0 {
        // 内核若仍回退 active, 这个 fd 会替 init 占住 active 的引用; 关掉不留痕.
        let _ = fs_close(no_ct);
    }

    println("[VT-USER] ready");
    // 等 host monitor 看到 ready 后送 Ctrl+Alt+F2. 4s 覆盖 monitor 连接/命令延迟;
    // 只存在于测试 cpio, 普通启动不会走这里.
    let req = Timespec {
        tv_sec: 4,
        tv_nsec: 0,
    };
    let _ = nanosleep(&req);

    // ── 1)~4) 子进程认领 VT2 作控制终端, 跑 open/切换/写/close 序列 ──
    // 父进程 (init) 永远没有控制终端 —— 这正是第 5 步能在 fd 0 上测回收的前提.
    let child = fork();
    if child == 0 {
        // 会话 leader 退出会走一遍挂断 (清前台组 + 释放控制终端), 也是被测路径.
        exit_group(vt_child_probe());
    }
    let Ok(child_pid) = i32::try_from(child) else {
        println("[VT-USER] FAIL: fork 返回值不是可用的 pid");
        return;
    };

    let mut status: i32 = 0;
    let reaped = wait_pid_status(child_pid, &mut status);
    line(|w| {
        w.s("[VT-USER] child reap=")
            .d(reaped)
            .s(" st=")
            .d(i64::from(status));
    });

    // ── 5) 回收断言: 父进程无控制终端, 借 fd 0 (console 绑 VT1) 试切 VT2 ──
    let to_vt2 = ioctl(0, VT_ACTIVATE, 2);
    line(|w| {
        w.s("[VT-USER] activate(2)=")
            .d(i64::from(to_vt2))
            .s(" (expect ")
            .d(i64::from(-ENXIO))
            .s(")");
    });

    let ok = no_ct == -ENXIO && reaped == i64::from(child_pid) && status == 0 && to_vt2 == -ENXIO;
    if ok {
        println("[VT-USER] PASS: no-ct ENXIO + ct-bound tty + close-reap");
    } else {
        println("[VT-USER] FAIL: no-ct ENXIO / child exit / close-reap mismatch");
    }
}

/// B-04.2: 若引导载荷带 `/opt/edgine-test/share/ahci-wake` 标记，fork 一个用户进程做块 I/O。
///
/// 标记文件只由 `x86_64_ahci_qd_boot_test.sh wake` 在重打 cpio 时注入；普通启动腿
/// `file_present` 即返回。fork 出的子进程 pid 已越过 `AHCI_BOOT_POLL_PID_MAX`，
/// 块 I/O 走 `process_block_prepare` 睡眠等待，而不是启动期轮询。
///
/// 二启由启动期 `throttling.iops-total=20` 把 sd1 的单次完成拉长；等待 8 s
/// 后对最后一块 AHCI 盘做 128 次单扇区原始读，验证睡眠等待与完成中断唤醒。
fn ahci_wake_probe() {
    if !file_present(b"/opt/edgine-test/share/ahci-wake\0") {
        return;
    }
    let pid = fork();
    if pid == 0 {
        println("[AHCI-WAKE] READY");
        // QMP 统计 helper 是独立 Python 进程，启动+握手通常 0.3–1 s；8 s 留足
        // 窗口。nanosleep 可能被信号打断立即返回，故用单调时钟兜底到绝对 8 s。
        let mut start = Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        let _ = clock_gettime(CLOCK_MONOTONIC, &mut start);
        loop {
            let mut now = Timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            let _ = clock_gettime(CLOCK_MONOTONIC, &mut now);
            let elapsed = (now.tv_sec - start.tv_sec)
                .saturating_mul(1_000_000_000)
                .saturating_add(now.tv_nsec - start.tv_nsec);
            if elapsed >= 8_000_000_000 {
                break;
            }
            let remain = 8_000_000_000i64.saturating_sub(elapsed).min(50_000_000);
            let delay = Timespec {
                tv_sec: 0,
                tv_nsec: remain,
            };
            let _ = nanosleep(&delay);
        }
        let fault = ahci_qd_fault();
        if fault != -38 {
            if fault < 0 {
                println("[AHCI-WAKE] FAULT PASS");
            } else {
                print("[AHCI-WAKE] FAULT FAIL rc=");
                print_dec(i64::from(fault));
                print_char(b'\n');
                proc_exit(23);
            }
        }
        let race = ahci_qd_race();
        if race != -38 {
            if race == 0 {
                println("[AHCI-WAKE] RACE PASS");
            } else {
                print("[AHCI-WAKE] RACE FAIL rc=");
                print_dec(i64::from(race));
                print_char(b'\n');
                proc_exit(24);
            }
        }
        let rc = ahci_qd_wake(128);
        if rc <= 0 {
            print("[AHCI-WAKE] FAIL: qd wake rc=");
            print_dec(i64::from(rc));
            print_char(b'\n');
            proc_exit(22);
        }
        print("[AHCI-WAKE] PASS completed=");
        print_dec(i64::from(rc));
        print_char(b'\n');
        proc_exit(0);
    }
    let Ok(pid) = i32::try_from(pid) else {
        println("[AHCI-WAKE] FAIL: fork pid overflow");
        return;
    };
    let status = wait_pid(pid);
    print("[AHCI-WAKE] child rc=");
    print_dec(status);
    print_char(b'\n');
}

// ============================================================
// EGDF 用户态驱动 E2E 探针（x86_64 + QEMU edu）
// ============================================================

#[cfg(target_arch = "x86_64")]
extern "C" fn egdf_irq_handler(_signum: i32) {
    EGDF_IRQ_HITS.fetch_add(1, Ordering::AcqRel);
}

#[cfg(target_arch = "x86_64")]
fn egdf_fail(stage: &str, rc: i64) {
    print("[EGDF-USER] FAIL: ");
    print(stage);
    print(" rc=");
    print_dec(rc);
    print_char(b'\n');
}

#[cfg(target_arch = "x86_64")]
fn egdf_read_info(node: u32) -> Option<EgdfDriverInfo> {
    let mut info = EgdfDriverInfo::default();
    let rc = egdf_driver(
        EGDF_DRIVER_INFO,
        u64::from(node),
        core::ptr::from_mut(&mut info) as u64,
        0,
    );
    if rc != 0 {
        egdf_fail("info", rc);
        return None;
    }
    Some(info)
}

#[cfg(target_arch = "x86_64")]
fn egdf_wait_irq() -> bool {
    let Some(start) = monotonic_ms() else {
        return false;
    };
    let deadline = start.saturating_add(EGDF_IRQ_TIMEOUT_MS);
    while EGDF_IRQ_HITS.load(Ordering::Acquire) == 0 {
        if monotonic_ms().is_some_and(|now| now >= deadline) {
            return false;
        }
        let nap = Timespec {
            tv_sec: 0,
            tv_nsec: 1_000_000,
        };
        let _ = nanosleep(&nap);
    }
    true
}

/// 证明链：枚举 capable 节点 → BIND → MAP → 读 edu ID → ALIVE 写读反码 →
/// 写 `IRQ_RAISE` → 等 SIGUSR1 → 读 `IRQ_STATUS` → 写 `IRQ_ACK` 清设备 → 系统调用
/// ACK 解屏蔽 → UNMAP → UNBIND。普通构建（无 feature）在第一步打印 SKIP.
#[cfg(target_arch = "x86_64")]
fn egdf_user_driver_probe() {
    let count = egdf_driver(EGDF_DRIVER_COUNT, 0, 0, 0);
    if count == 0 {
        println("[EGDF-USER] SKIP: no user-driver capable node");
        return;
    }
    if count < 0 {
        egdf_fail("count", count);
        return;
    }

    let node_rc = egdf_driver(EGDF_DRIVER_NODE_AT, 0, 0, 0);
    if node_rc < 0 {
        egdf_fail("node-at", node_rc);
        return;
    }
    let node = u32::try_from(node_rc).expect("EGDF node id 超出 u32");

    let Some(info) = egdf_read_info(node) else {
        return;
    };
    if info.flags & EGDF_INFO_FLAG_CAPABLE == 0
        || info.mmio_base == 0
        || info.mmio_size != EGDF_TEST_MMIO_SIZE
        || info.irq >= 16
    {
        egdf_fail("info-fields", i64::from(info.flags));
        return;
    }

    let bind_rc = egdf_driver(EGDF_DRIVER_BIND, u64::from(node), 0, 0);
    if bind_rc != 0 {
        egdf_fail("bind", bind_rc);
        return;
    }
    // 负控制：同一进程重复 bind 必须被 EBUSY 拒绝.
    let bind_twice_rc = egdf_driver(EGDF_DRIVER_BIND, u64::from(node), 0, 0);
    if bind_twice_rc >= 0 {
        egdf_fail("bind-twice", bind_twice_rc);
        return;
    }

    let map_rc = egdf_driver(EGDF_DRIVER_MAP, u64::from(node), 0, 0);
    if map_rc <= 0 {
        egdf_fail("map", map_rc);
        return;
    }
    let va = usize::try_from(map_rc).expect("EGDF map VA 超出 usize");

    let Some(seq) = egdf_mmio_irq_stage(node, va, info.irq) else {
        return;
    };
    if !egdf_unmap_unbind_stage(node, va) {
        return;
    }

    println("[EGDF-USER] PASS: bind/map/irq/ack/unbind");
    print("[EGDF-USER]   node=");
    print_dec(i64::from(node));
    print(" irq=");
    print_dec(i64::from(info.irq));
    print(" seq=");
    print_dec(i64::from(seq));
    print_char(b'\n');
}

/// x86_64 之外没有 EGDF edu 测试设备；保留同名空函数使 `_start` 调用点两架构同形.
#[cfg(not(target_arch = "x86_64"))]
fn egdf_user_driver_probe() {}

/// `MMIO`/真实 IRQ 阶段：edu ID、ALIVE、SIGUSR1、`IRQ_STATUS`、设备 ACK、系统调用 ACK.
/// 成功返回 `irq_seq`；任一断言失败打印 `[EGDF-USER] FAIL` 并返回 `None`.
#[cfg(target_arch = "x86_64")]
fn egdf_mmio_irq_stage(node: u32, va: usize, irq: u32) -> Option<u32> {
    // edu 0x00 = identification, 固定 0x010000ED.
    // SAFETY: `va` 来自内核 `EGDF_DRIVER_MAP` 的 4 KiB MMIO 映射，0x00 落在窗口内；
    // 只做一次 u32 volatile 读，不构造引用、不越界.
    let id = unsafe { core::ptr::read_volatile(va as *const u32) };
    if id != 0x0100_00ED {
        egdf_fail("edu-id", i64::from(id));
        return None;
    }

    // edu 0x04 = liveness, 读回写入值的按位反码.
    let pattern = 0x1234_5678u32;
    // SAFETY: 0x04 在 4 KiB 映射内；写 `u32` 以触发 edu liveness 回读，不构造引用.
    unsafe {
        core::ptr::write_volatile((va + 0x04) as *mut u32, pattern);
    }
    // SAFETY: 同窗口 0x04 的 volatile 读；值由设备按位取反，不能缓存.
    let alive = unsafe { core::ptr::read_volatile((va + 0x04) as *const u32) };
    if alive != !pattern {
        egdf_fail("edu-alive", i64::from(alive));
        return None;
    }

    if rt_sigaction(EGDF_IRQ_SIGNAL, egdf_irq_handler as *const () as u64) != 0 {
        egdf_fail("sigaction", -1);
        return None;
    }
    EGDF_IRQ_HITS.store(0, Ordering::Release);

    // edu 0x60 = IRQ raise, 写 1 抬起 INTx.
    // SAFETY: 0x60 在 4 KiB 映射内；写入单次 u32 触发设备中断，不构造引用.
    unsafe {
        core::ptr::write_volatile((va + 0x60) as *mut u32, 1);
    }
    if !egdf_wait_irq() {
        egdf_fail(
            "irq-timeout",
            i64::from(EGDF_IRQ_HITS.load(Ordering::Acquire)),
        );
        return None;
    }

    // 设备侧状态必须先看到 bit0，再写 0x64 清中断源.
    // SAFETY: 0x24 在 4 KiB 映射内；volatile 读设备状态，不构造引用.
    let irq_status = unsafe { core::ptr::read_volatile((va + 0x24) as *const u32) };
    if irq_status & 1 == 0 {
        egdf_fail("irq-status", i64::from(irq_status));
        return None;
    }
    // SAFETY: 0x64 在 4 KiB 映射内；写入读到的状态值清设备中断源，不构造引用.
    unsafe {
        core::ptr::write_volatile((va + 0x64) as *mut u32, irq_status);
    }

    let masked_info = egdf_read_info(node)?;
    if masked_info.irq_seq < 1 || masked_info.flags & EGDF_INFO_FLAG_IRQ_MASKED == 0 {
        egdf_fail("irq-masked", i64::from(masked_info.flags));
        return None;
    }

    let ack_rc = egdf_driver(EGDF_DRIVER_IRQ_ACK, u64::from(irq), 0, 0);
    if ack_rc != 0 {
        egdf_fail("irq-ack", ack_rc);
        return None;
    }
    let acked_info = egdf_read_info(node)?;
    if acked_info.flags & EGDF_INFO_FLAG_IRQ_MASKED != 0 {
        egdf_fail("irq-unmask", i64::from(acked_info.flags));
        return None;
    }

    Some(masked_info.irq_seq)
}

/// 收尾阶段：UNMAP → UNBIND → 最终 INFO 不得再报告 `BOUND` / `MAPPED`.
#[cfg(target_arch = "x86_64")]
fn egdf_unmap_unbind_stage(node: u32, va: usize) -> bool {
    let unmap_rc = egdf_driver(
        EGDF_DRIVER_UNMAP,
        u64::from(node),
        u64::try_from(va).expect("EGDF map VA 超出 u64"),
        EGDF_TEST_MMIO_SIZE,
    );
    if unmap_rc != 0 {
        egdf_fail("unmap", unmap_rc);
        return false;
    }
    let unbind_rc = egdf_driver(EGDF_DRIVER_UNBIND, u64::from(node), 0, 0);
    if unbind_rc != 0 {
        egdf_fail("unbind", unbind_rc);
        return false;
    }

    let Some(final_info) = egdf_read_info(node) else {
        return false;
    };
    if final_info.flags & EGDF_INFO_FLAG_BOUND != 0 || final_info.flags & EGDF_INFO_FLAG_MAPPED != 0
    {
        egdf_fail("final-flags", i64::from(final_info.flags));
        return false;
    }
    true
}

// ============================================================
// msync 端到端探针
// ============================================================

/// 探针文件路径 (落在当前引导根/EGFS 直根上).
const MSYNC_PROBE_PATH: &[u8] = b"/msync-probe\0";
/// 探针页大小; 与内核页大小一致 (用户 ABI 固定 4 KiB).
const MSYNC_PROBE_PAGE: usize = 4096;
/// 整页写回模式.
const MSYNC_PROBE_PATTERN: [u8; 32] = [0xA5; 32];
/// 短文件写回模式 (8 字节写入, 文件只有 5 字节).
const MSYNC_SHORT_PATTERN: [u8; 8] = *b"ABCDEFGH";

/// 打印 msync 探针失败并返回; `rc` 为失败阶段读数.
fn msync_fail(stage: &str, rc: i64) {
    print("[MSYNC] FAIL: ");
    print(stage);
    print(" rc=");
    print_dec(rc);
    print_char(b'\n');
}

/// 真实用户态 msync 端到端探针.
///
/// 第一段在 ramfs 建 4 KiB 文件并 `MAP_SHARED` 映射, 写模式后 `msync`,
/// 再 `munmap`/`close` 销毁页缓存与映射, 重开文件读回模式 —— 只有
/// `vfs_writeback_inode` 真把页写回 inode, 重开才能读到.
/// 第二段用 5 字节文件验证末页按文件大小截断, 8 字节映射写入不得把文件扩成 8 字节.
fn msync_probe() {
    let _ = fs_unlink(MSYNC_PROBE_PATH);
    let page_len = u64::try_from(MSYNC_PROBE_PAGE).expect("msync 探针页大小必在 u64 范围");
    if !msync_probe_full_page(page_len) {
        return;
    }
    if !msync_probe_short_tail(page_len) {
        return;
    }
    println("[MSYNC] PASS: MAP_SHARED writeback + short-tail truncation");
}

/// 第一段: 整页共享映射写回; 失败打印并返回 false.
fn msync_probe_full_page(page_len: u64) -> bool {
    let page_len_i64 = i64::try_from(MSYNC_PROBE_PAGE).expect("msync 探针页大小必在 i64 范围");
    let fd = fs_open(MSYNC_PROBE_PATH, O_RDWR | O_CREAT | O_TRUNC, 0o644);
    if fd < 0 {
        msync_fail("open", i64::from(fd));
        return false;
    }
    let trunc = ftruncate(fd, page_len_i64);
    if trunc != 0 {
        msync_fail("ftruncate", i64::from(trunc));
        let _ = fs_close(fd);
        return false;
    }
    // ftruncate 后确认 fd 看到的大小确实是整页；若这里不是，后面的 msync
    // 写回会因 inode 大小为 0 而静默写 0 字节.
    let truncated = lseek(fd, 0, 2);
    if truncated != page_len_i64 {
        msync_fail("lseek-size", truncated);
        let _ = fs_close(fd);
        return false;
    }
    let addr = mmap(0, page_len, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if addr <= 0 {
        msync_fail("mmap", addr);
        let _ = fs_close(fd);
        return false;
    }
    let Some(base) = usize::try_from(addr).ok() else {
        msync_fail("mmap-addr", addr);
        let _ = munmap(addr.cast_unsigned(), page_len);
        let _ = fs_close(fd);
        return false;
    };
    // SAFETY: `base` 来自成功的 mmap, 映射长度为 MSYNC_PROBE_PAGE 且可写;
    // 复制 32 字节不超过该区间.
    unsafe {
        core::ptr::copy_nonoverlapping(
            MSYNC_PROBE_PATTERN.as_ptr(),
            base as *mut u8,
            MSYNC_PROBE_PATTERN.len(),
        );
    }
    // 共享映射必须与页缓存同帧: 写入后立刻从用户 VA 读回，若这里就不匹配，
    // 说明缺页/映射别名出错，后面的 msync 写回只是把错误页抄进文件。
    let mut mapped_readback = [0u8; 32];
    // SAFETY: `base` 是成功的 `MAP_SHARED` 可写映射，读 32 字节不越过映射区.
    unsafe {
        core::ptr::copy_nonoverlapping(base as *const u8, mapped_readback.as_mut_ptr(), 32);
    }
    if mapped_readback != MSYNC_PROBE_PATTERN {
        msync_fail("map-readback", 0);
        let _ = munmap(addr.cast_unsigned(), page_len);
        let _ = fs_close(fd);
        return false;
    }
    let zero_rc = msync(addr.cast_unsigned(), 0, MS_SYNC);
    if zero_rc != 0 {
        msync_fail("msync-zero-length", zero_rc);
        let _ = munmap(addr.cast_unsigned(), page_len);
        let _ = fs_close(fd);
        return false;
    }
    let sync_rc = msync(addr.cast_unsigned(), page_len, MS_SYNC);
    if sync_rc != 0 {
        msync_fail("full-sync", sync_rc);
        let _ = munmap(addr.cast_unsigned(), page_len);
        let _ = fs_close(fd);
        return false;
    }
    // msync 返回后立刻用独立 fd 从文件读: 若这里就错，写回路径本身有问题；
    // 若这里对、close/munmap 后重开才错，问题在缓存失效/关闭路径而不是 msync.
    let check_fd = fs_open(MSYNC_PROBE_PATH, O_RDONLY, 0);
    if check_fd < 0 {
        msync_fail("post-sync-open", i64::from(check_fd));
        let _ = munmap(addr.cast_unsigned(), page_len);
        let _ = fs_close(fd);
        return false;
    }
    let mut post_sync = [0u8; 32];
    let post_n = fs_read(check_fd, &mut post_sync);
    let post_close = fs_close(check_fd);
    if post_n != 32 || post_sync != MSYNC_PROBE_PATTERN || post_close != 0 {
        msync_fail("post-sync-readback", i64::from(post_n));
        let _ = munmap(addr.cast_unsigned(), page_len);
        let _ = fs_close(fd);
        return false;
    }
    let unmap_rc = munmap(addr.cast_unsigned(), page_len);
    let close_rc = fs_close(fd);
    if unmap_rc != 0 || close_rc != 0 {
        msync_fail("unmap-close", unmap_rc + i64::from(close_rc));
        return false;
    }

    let rfd = fs_open(MSYNC_PROBE_PATH, O_RDONLY, 0);
    if rfd < 0 {
        msync_fail("reopen", i64::from(rfd));
        return false;
    }
    let mut readback = [0u8; 32];
    let n = fs_read(rfd, &mut readback);
    let rclose = fs_close(rfd);
    if n != 32 || readback != MSYNC_PROBE_PATTERN || rclose != 0 {
        msync_fail("readback", i64::from(n));
        return false;
    }
    true
}

/// 第二段: 5 字节文件末页截断; 失败打印并返回 false.
fn msync_probe_short_tail(page_len: u64) -> bool {
    let _ = fs_unlink(MSYNC_PROBE_PATH);
    let fd = fs_open(MSYNC_PROBE_PATH, O_RDWR | O_CREAT | O_TRUNC, 0o644);
    if fd < 0 {
        msync_fail("short-open", i64::from(fd));
        return false;
    }
    let wrote = fs_write(fd, b"12345");
    if wrote != 5 {
        msync_fail("short-write", i64::from(wrote));
        let _ = fs_close(fd);
        return false;
    }
    let addr = mmap(0, page_len, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if addr <= 0 {
        msync_fail("short-mmap", addr);
        let _ = fs_close(fd);
        return false;
    }
    let Some(base) = usize::try_from(addr).ok() else {
        msync_fail("short-addr", addr);
        let _ = munmap(addr.cast_unsigned(), page_len);
        let _ = fs_close(fd);
        return false;
    };
    // SAFETY: 同第一段; 短文件仍映射整页, 写 8 字节不超过页区间.
    unsafe {
        core::ptr::copy_nonoverlapping(
            MSYNC_SHORT_PATTERN.as_ptr(),
            base as *mut u8,
            MSYNC_SHORT_PATTERN.len(),
        );
    }
    let sync_rc = msync(addr.cast_unsigned(), page_len, MS_SYNC);
    let unmap_rc = munmap(addr.cast_unsigned(), page_len);
    let close_rc = fs_close(fd);
    if sync_rc != 0 || unmap_rc != 0 || close_rc != 0 {
        msync_fail("short-sync", sync_rc + unmap_rc + i64::from(close_rc));
        return false;
    }
    let rfd = fs_open(MSYNC_PROBE_PATH, O_RDONLY, 0);
    if rfd < 0 {
        msync_fail("short-reopen", i64::from(rfd));
        return false;
    }
    let mut readback = [0u8; 8];
    let n = fs_read(rfd, &mut readback);
    let rclose = fs_close(rfd);
    let _ = fs_unlink(MSYNC_PROBE_PATH);
    if n != 5 || readback[..5] != b"ABCDE"[..] || rclose != 0 {
        msync_fail("short-readback", i64::from(n));
        return false;
    }
    true
}

/// IPC 管道端到端探针 (回归锁: 管道已纳入 VFS fd 对象模型).
///
/// 覆盖 `pipe()` 创建 → `write` 写端 → `read` 读端 → `close` 两端全链路
/// (`functions/fs/pipe_fd.rs` + `functions/fs/io.rs` 的 VFS fd 路由).
fn pipe_probe() {
    let mut fds = [-1i32; 2];
    let rc = pipe_create(&mut fds);
    if rc != 0 || fds[0] < 0 || fds[1] < 0 || fds[0] == fds[1] {
        print("[pipe] FAIL: pipe() rc=");
        print_dec(i64::from(rc));
        print(" fds=");
        print_dec(i64::from(fds[0]));
        print_char(b'/');
        print_dec(i64::from(fds[1]));
        print_char(b'\n');
        return;
    }

    let payload = b"edgine-pipe";
    let wrote = fs_write(fds[1], payload);
    let mut buf = [0u8; 16];
    let read = fs_read(fds[0], &mut buf);
    // 先关读端再关写端 (顺序无关; 两端都关后槽位才回收)
    let close_r = fs_close(fds[0]);
    let close_w = fs_close(fds[1]);

    let ok = wrote == i32::try_from(payload.len()).expect("探针载荷长度超出 i32")
        && read == wrote
        && buf[..payload.len()] == *payload
        && close_r == 0
        && close_w == 0;
    if ok {
        print("[pipe] CREATE+RW ok (rfd=");
        print_dec(i64::from(fds[0]));
        print(", wfd=");
        print_dec(i64::from(fds[1]));
        println(")");
    } else {
        print("[pipe] FAIL: write=");
        print_dec(i64::from(wrote));
        print(" read=");
        print_dec(i64::from(read));
        print(" close=");
        print_dec(i64::from(close_r));
        print_char(b'/');
        print_dec(i64::from(close_w));
        print_char(b'\n');
    }
}

// ============================================================
// timerfd 阻塞 read e2e
// ============================================================

/// 阻塞 read 的到期时间与最小耗时判据 (留足 tick 与调度粒度余量).
const TIMERFD_DELAY_MS: u64 = 50;
const TIMERFD_MIN_ELAPSED_MS: u64 = 25;

/// 真 syscall 路径验证 timerfd: 阻塞 read 睡到到期并返回 1 tick,
/// 非阻塞 fd 在未到期时返回 `EAGAIN`. 失败只打印不退出, 由启动断言判红.
/// uaccess 只读指针探针: `clone` 的 `parent_tid` 指向 `.text` 只读页时,
/// 内核必须在写前预检处返回 `EFAULT`, 不得进入裸 store.
fn uaccess_probe() {
    // `uaccess_probe` 自身位于 `.text` (只读, 无 COW 标记); 用它当 TID 回写地址.
    let ro_ptr = uaccess_probe as *const () as usize as *mut i32;
    let rc = unsafe {
        // SAFETY: 栈取 BSS 静态块; `child_tid = null` 跳过 CHILD_SETTID/CLEARTID;
        // parent_tid 指向只读 .text, 预期在 TID 回写预检处失败.
        clone_thread(
            THREAD_CLONE_FLAGS,
            thread_stack_top(&THREAD_STACKS[0]),
            ro_ptr,
            core::ptr::null_mut(),
            0,
            uaccess_ro_child,
            0,
        )
    };
    if rc != -14 {
        print("[UACCESS] FAIL: readonly clone rc=");
        print_dec(rc);
        print("\n");
        return;
    }
    print("[UACCESS] PASS: readonly clone EFAULT\n");
}

/// uaccess 只读探针的 clone 入口 (仅在回归失效、clone 意外成功时才会运行).
extern "C" fn uaccess_ro_child(_arg: u64) {
    proc_exit(0);
}

// ============================================================
// LC-0-d: `[COMPAT]` 事件等待端到端探针
// ============================================================

/// 已注册 `rseq` 用户区的清理守卫.
///
/// 注册成功后任何离开作用域的路径都必须注销: 内核在每次返回用户态时按登记
/// 指针刷新 CPU ID, 若栈上区域已被后续栈帧复用, 刷新写会改写仍在使用的局部变量.
struct RseqGuard {
    /// 指向栈上注册区域的裸指针 (生命周期由调用帧保证长于守卫).
    area: *mut Rseq,
    /// 是否仍处于已注册状态.
    active: bool,
}

impl RseqGuard {
    /// 显式注销并返回 syscall 结果; 已注销时返回 0.
    fn unregister(&mut self) -> i64 {
        if !self.active {
            return 0;
        }
        self.active = false;
        rseq(self.area, 33, 1, 0)
    }
}

impl Drop for RseqGuard {
    fn drop(&mut self) {
        if self.active {
            // 忽略理由：Drop 兜底路径无法上报注销结果，且正常路径已显式注销。
            let _ = rseq(self.area, 33, 1, 0);
        }
    }
}

/// `[COMPAT]` 事件等待探针 — 四个入口 × 四类语义.
///
/// - 正超时: 空管道读端上 `poll/select/pselect6/epoll_wait` 必须落在窗口内返 0;
/// - 事件先到: 写入字节后立即返 1 (epoll 用延迟写子进程覆盖"睡后才就绪");
/// - 零超时: 无事件立即返 0;
/// - 信号中断: 子进程 `tgkill(SIGUSR1)` 打断 `poll(-1 等价的长超时)` 返 `EINTR`.
///
/// 任一腿失败打印 `[COMPAT] FAIL: <tag>`, 全过打印单行 `[COMPAT] PASS`;
/// `scripts/qemu_boot_test.sh` 对两类标记做 fail-closed 断言.
/// LC-3-c: 注册 33 字节扩展 `rseq` 用户区并核对 `node_id`/`mm_cid` 刷新后注销.
fn lc3_rseq_probe() {
    let mut area = Rseq::zeroed();
    let area_ptr = &raw mut area;
    let rc = rseq(area_ptr, 33, 0, 0);
    let parent_cid = area.mm_cid;
    if rc != 0
        || area.cpu_id == u32::MAX
        || area.node_id == u32::MAX
        || parent_cid == 0
        || parent_cid == u32::MAX
    {
        line(|w| {
            w.s("[COMPAT] LC3 RSEQ FAIL rc=")
                .d(rc)
                .s(" cpu=")
                .d(i64::from(area.cpu_id))
                .s(" node=")
                .d(i64::from(area.node_id))
                .s(" mm_cid=")
                .d(i64::from(area.mm_cid));
        });
        return;
    }
    let mut guard = RseqGuard {
        area: area_ptr,
        active: true,
    };

    // TM-5 后 fork 子进程拥有独立 MmStruct，per-mm 的 mm_cid 编号各自从 1
    // 起算，因此子进程与父进程同号属于合法结果；这里只校验两侧编号均有效.
    let mut fds = [0i32; 2];
    if pipe_create(&mut fds) != 0 {
        line(|w| {
            w.s("[COMPAT] LC3 RSEQ FAIL pipe_create");
        });
        return;
    }
    let child = fork();
    if child == 0 {
        let _ = fs_close(fds[0]);
        let mut child_area = Rseq::zeroed();
        let child_rc = rseq(&raw mut child_area, 33, 0, 0);
        let child_cid = if child_rc == 0 {
            child_area.mm_cid
        } else {
            u32::MAX
        };
        let bytes = child_cid.to_ne_bytes();
        let _ = fs_write(fds[1], &bytes);
        let _ = fs_close(fds[1]);
        if child_rc == 0 {
            let _ = rseq(&raw mut child_area, 33, 1, 0);
        }
        proc_exit(0);
    }
    let _ = fs_close(fds[1]);
    let mut buf = [0u8; 4];
    let read = fs_read(fds[0], &mut buf);
    let _ = fs_close(fds[0]);
    let _ = wait_pid(i32::try_from(child).expect("fork 返回的 pid 超出 i32"));
    let child_cid = u32::from_ne_bytes(buf);
    let ok = read == 4 && child_cid != 0 && child_cid != u32::MAX;
    let unreg = guard.unregister();
    if !ok {
        line(|w| {
            w.s("[COMPAT] LC3 RSEQ FAIL read=")
                .d(i64::from(read))
                .s(" parent_cid=")
                .d(i64::from(parent_cid))
                .s(" child_cid=")
                .d(i64::from(child_cid))
                .s(" unreg=")
                .d(unreg);
        });
        return;
    }
    if unreg == 0 {
        println("[COMPAT] LC3 RSEQ PASS");
    } else {
        line(|w| {
            w.s("[COMPAT] LC3 RSEQ FAIL unregister rc=").d(unreg);
        });
    }
}

fn compat_probe() {
    let poll_ok = compat_poll_leg();
    let select_ok = compat_select_leg();
    let pselect_ok = compat_pselect_leg();
    let epoll_ok = compat_epoll_leg();
    let eintr_ok = compat_eintr_leg();
    if poll_ok && select_ok && pselect_ok && epoll_ok && eintr_ok {
        println("[COMPAT] PASS: poll/select/pselect6/epoll timeout+ready+EINTR");
    }
}

/// 探针失败单行输出: 标记 + 失败标签 + 返回码 + 已耗毫秒.
fn compat_fail(tag: &str, rc: i32, elapsed: i64) {
    print("[COMPAT] FAIL: ");
    print(tag);
    print(" rc=");
    print_dec(i64::from(rc));
    print(" ms=");
    print_dec(elapsed);
    print_char(b'\n');
}

/// 建一对管道; 失败返回 `None`.
fn compat_pipe() -> Option<(i32, i32)> {
    let mut fds = [0i32; 2];
    if pipe_create(&mut fds) != 0 {
        return None;
    }
    Some((fds[0], fds[1]))
}

/// 自 `start` 起的毫秒差; 时钟不可读时 `-1`.
fn compat_elapsed(start: u64) -> i64 {
    monotonic_ms().map_or(-1, |now| {
        i64::try_from(now.saturating_sub(start)).unwrap_or(i64::MAX)
    })
}

/// 超时窗口判据: 下界挡住"立即返回", 上界挡住"没睡/睡死".
fn compat_in_window(elapsed: i64, min: i64, max: i64) -> bool {
    elapsed >= min && elapsed <= max
}

/// 置 `fd_set` 的 fd 位 (`fd >= 64` 时跨字).
fn compat_fd_set_bit(set: &mut FdSet, fd: i32) {
    let Ok(index) = usize::try_from(fd) else {
        return;
    };
    let word = index / 64;
    let bit = u32::try_from(index % 64).unwrap_or(0);
    if let Some(slot) = set.get_mut(word) {
        *slot |= 1u64 << bit;
    }
}

/// `fd_set` 的 fd 位是否仍置位.
fn compat_fd_set_has(set: &FdSet, fd: i32) -> bool {
    let Ok(index) = usize::try_from(fd) else {
        return false;
    };
    let bit = u32::try_from(index % 64).unwrap_or(0);
    set.get(index / 64)
        .is_some_and(|word| (word >> bit) & 1 == 1)
}

/// poll 腿: 正超时 / 零超时 / 事件先到.
fn compat_poll_leg() -> bool {
    let Some((read_fd, write_fd)) = compat_pipe() else {
        compat_fail("poll-pipe", -1, -1);
        return false;
    };
    let mut fds = [PollFd {
        fd: read_fd,
        events: POLLIN,
        revents: 0,
    }];
    let Some(start) = monotonic_ms() else {
        compat_fail("poll-clock", -1, -1);
        return false;
    };
    let timeout_rc = poll(&mut fds, 40);
    let elapsed = compat_elapsed(start);
    if timeout_rc != 0 || !compat_in_window(elapsed, 20, 500) {
        compat_fail("poll-timeout", timeout_rc, elapsed);
        return false;
    }
    let zero_rc = poll(&mut fds, 0);
    if zero_rc != 0 {
        compat_fail("poll-zero", zero_rc, compat_elapsed(start));
        return false;
    }
    if fs_write(write_fd, b"x") != 1 {
        compat_fail("poll-write", -1, -1);
        return false;
    }
    let ready_rc = poll(&mut fds, 0);
    if ready_rc != 1 || fds[0].revents & POLLIN == 0 {
        compat_fail("poll-ready", ready_rc, compat_elapsed(start));
        return false;
    }
    let _ = fs_close(read_fd);
    let _ = fs_close(write_fd);
    true
}

/// select 腿: 正超时(位图必须被清零) / 事件先到(位图必须保留).
fn compat_select_leg() -> bool {
    let Some((read_fd, write_fd)) = compat_pipe() else {
        compat_fail("select-pipe", -1, -1);
        return false;
    };
    let mut set: FdSet = [0u64; 16];
    compat_fd_set_bit(&mut set, read_fd);
    let mut timeout = Timeval {
        tv_sec: 0,
        tv_usec: 40_000,
    };
    let Some(start) = monotonic_ms() else {
        compat_fail("select-clock", -1, -1);
        return false;
    };
    let timeout_rc = select_read(read_fd + 1, &mut set, &mut timeout);
    let elapsed = compat_elapsed(start);
    if timeout_rc != 0 || !compat_in_window(elapsed, 20, 500) || compat_fd_set_has(&set, read_fd) {
        compat_fail("select-timeout", timeout_rc, elapsed);
        return false;
    }
    if fs_write(write_fd, b"s") != 1 {
        compat_fail("select-write", -1, -1);
        return false;
    }
    compat_fd_set_bit(&mut set, read_fd);
    let mut zero = Timeval {
        tv_sec: 0,
        tv_usec: 0,
    };
    let ready_rc = select_read(read_fd + 1, &mut set, &mut zero);
    if ready_rc != 1 || !compat_fd_set_has(&set, read_fd) {
        compat_fail("select-ready", ready_rc, compat_elapsed(start));
        return false;
    }
    let _ = fs_close(read_fd);
    let _ = fs_close(write_fd);
    true
}

/// pselect6 腿: 正超时 / 事件先到 (第 6 参 NULL, 不替换掩码).
fn compat_pselect_leg() -> bool {
    let Some((read_fd, write_fd)) = compat_pipe() else {
        compat_fail("pselect-pipe", -1, -1);
        return false;
    };
    let mut set: FdSet = [0u64; 16];
    compat_fd_set_bit(&mut set, read_fd);
    let timeout = Timespec {
        tv_sec: 0,
        tv_nsec: 40_000_000,
    };
    let Some(start) = monotonic_ms() else {
        compat_fail("pselect-clock", -1, -1);
        return false;
    };
    let timeout_rc = pselect6_read(read_fd + 1, &mut set, &timeout);
    let elapsed = compat_elapsed(start);
    if timeout_rc != 0 || !compat_in_window(elapsed, 20, 500) || compat_fd_set_has(&set, read_fd) {
        compat_fail("pselect-timeout", timeout_rc, elapsed);
        return false;
    }
    if fs_write(write_fd, b"p") != 1 {
        compat_fail("pselect-write", -1, -1);
        return false;
    }
    compat_fd_set_bit(&mut set, read_fd);
    let zero = Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    let ready_rc = pselect6_read(read_fd + 1, &mut set, &zero);
    if ready_rc != 1 || !compat_fd_set_has(&set, read_fd) {
        compat_fail("pselect-ready", ready_rc, compat_elapsed(start));
        return false;
    }
    let _ = fs_close(read_fd);
    let _ = fs_close(write_fd);
    true
}

/// epoll 腿: 正超时 / 延迟事件(子进程睡 25ms 后写管道 → 必须被唤醒).
fn compat_epoll_leg() -> bool {
    let Some((read_fd, write_fd)) = compat_pipe() else {
        compat_fail("epoll-pipe", -1, -1);
        return false;
    };
    let epfd = epoll_create1(0);
    if epfd < 0 {
        compat_fail("epoll-create", epfd, -1);
        return false;
    }
    let event = EpollEvent {
        events: EPOLLIN,
        data: 0xC0DE_1234,
    };
    if epoll_ctl_add(epfd, read_fd, &event) != 0 {
        compat_fail("epoll-ctl", -1, -1);
        return false;
    }
    let mut out = [EpollEvent { events: 0, data: 0 }; 2];
    let Some(start) = monotonic_ms() else {
        compat_fail("epoll-clock", -1, -1);
        return false;
    };
    let timeout_rc = epoll_wait(epfd, &mut out, 40);
    let elapsed = compat_elapsed(start);
    if timeout_rc != 0 || !compat_in_window(elapsed, 20, 500) {
        compat_fail("epoll-timeout", timeout_rc, elapsed);
        return false;
    }

    // 计时起点必须早于 fork: 若父进程在 fork 返回后被宿主抢占到子进程
    // 睡完 25ms 之后才记起点, `delayed_elapsed` 会把真实阻塞等待误判成
    // 不足 5ms 的假红; 从 fork 前起算, 判窗覆盖子进程完整延迟链.
    let delayed_start = monotonic_ms().unwrap_or(0);
    let child = fork();
    if child == 0 {
        let delay = Timespec {
            tv_sec: 0,
            tv_nsec: 25_000_000,
        };
        let _ = nanosleep(&delay);
        let _ = fs_write(write_fd, b"e");
        proc_exit(0);
    }
    let Ok(child_pid) = i32::try_from(child) else {
        compat_fail("epoll-fork", -1, -1);
        return false;
    };
    let ready_rc = epoll_wait(epfd, &mut out, 300);
    let delayed_elapsed = compat_elapsed(delayed_start);
    let _ = wait_pid(child_pid);
    let flags = out[0].events;
    let user_data = out[0].data;
    // 上界放宽到 1000ms: epoll_wait 自身 300ms 超时由 rc 担保, 上限只防时钟异常,
    // 留出宿主抢占余量避免把「事件已到但父进程 resume 晚」误判成假红.
    if ready_rc != 1
        || flags & EPOLLIN == 0
        || user_data != 0xC0DE_1234
        || !compat_in_window(delayed_elapsed, 5, 1000)
    {
        compat_fail("epoll-ready", ready_rc, delayed_elapsed);
        return false;
    }
    let _ = fs_close(read_fd);
    let _ = fs_close(write_fd);
    true
}

/// EINTR 腿: 子进程 150ms 后 `tgkill(SIGUSR1)` 打断父进程的长超时 `poll`.
///
/// 原延迟 30ms 在 QEMU TCG 抖动下可能早于父进程进入 `poll` 就发出信号, 形成
/// `rc=0 ms≈300` 的探针假红 (信号先被处理, 之后 poll 正常睡满 300ms); 放宽到
/// 150ms 后仍落在 5–400ms 判窗内, 只扩大「父进程先进入等待」的余量.
fn compat_eintr_leg() -> bool {
    const SIG_EINTR: i32 = 10; // SIGUSR1
    let Some((read_fd, write_fd)) = compat_pipe() else {
        compat_fail("eintr-pipe", -1, -1);
        return false;
    };
    if rt_sigaction(SIG_EINTR, compat_sig_handler as *const () as u64) != 0 {
        compat_fail("eintr-sigaction", -1, -1);
        return false;
    }
    let (Ok(tgid), Ok(thread_id)) = (i32::try_from(getpid()), i32::try_from(gettid())) else {
        compat_fail("eintr-ids", -1, -1);
        return false;
    };
    let child = fork();
    if child == 0 {
        let delay = Timespec {
            tv_sec: 0,
            tv_nsec: 150_000_000,
        };
        let _ = nanosleep(&delay);
        let _ = tgkill(tgid, thread_id, SIG_EINTR);
        proc_exit(0);
    }
    let Ok(child_pid) = i32::try_from(child) else {
        compat_fail("eintr-fork", -1, -1);
        return false;
    };
    let mut fds = [PollFd {
        fd: read_fd,
        events: POLLIN,
        revents: 0,
    }];
    let Some(start) = monotonic_ms() else {
        compat_fail("eintr-clock", -1, -1);
        return false;
    };
    let rc = poll(&mut fds, 300);
    let elapsed = compat_elapsed(start);
    let _ = wait_pid(child_pid);
    if rc != -4 || !compat_in_window(elapsed, 5, 400) {
        compat_fail("eintr-poll", rc, elapsed);
        return false;
    }
    // 中断后同一 fd 必须还能正常做非阻塞扫描 (等待登记已回滚).
    if poll(&mut fds, 0) != 0 {
        compat_fail("eintr-repoll", -1, compat_elapsed(start));
        return false;
    }
    let _ = fs_close(read_fd);
    let _ = fs_close(write_fd);
    true
}

/// EINTR 腿的空处理器 (只让信号"可投递", 不改变等待结论).
extern "C" fn compat_sig_handler(_signum: i32) {}

fn timerfd_probe() {
    let fd = timerfd_create(CLOCK_MONOTONIC, 0);
    if fd < 0 {
        print("[TIMERFD] FAIL: create fd=");
        print_dec(i64::from(fd));
        print_char(b'\n');
        return;
    }
    let spec = Itimerspec {
        interval_sec: 0,
        interval_nsec: 0,
        value_sec: i64::try_from(TIMERFD_DELAY_MS / 1_000).unwrap_or(0),
        value_nsec: i64::try_from((TIMERFD_DELAY_MS % 1_000) * 1_000_000).unwrap_or(0),
    };
    let start = monotonic_ms();
    let set_rc = timerfd_settime(fd, 0, &spec, None);
    let mut buf = [0u8; 8];
    let n = fs_read(fd, &mut buf);
    let elapsed_ms = start
        .and_then(|start| monotonic_ms().map(|now| now.saturating_sub(start)))
        .unwrap_or(0);
    let close_rc = fs_close(fd);
    let ticks = u64::from_le_bytes(buf);
    let blocking_ok = set_rc == 0
        && n == i32::try_from(buf.len()).unwrap_or(i32::MAX)
        && ticks == 1
        && elapsed_ms >= TIMERFD_MIN_ELAPSED_MS
        && close_rc == 0;

    let nonblock_fd = timerfd_create(CLOCK_MONOTONIC, TFD_NONBLOCK);
    let nonblock_rc = if nonblock_fd >= 0 {
        let rc = fs_read(nonblock_fd, &mut buf);
        let close = fs_close(nonblock_fd);
        if close == 0 { rc } else { i32::MIN }
    } else {
        i32::MIN
    };
    let nonblock_ok = nonblock_rc == -EAGAIN;

    if blocking_ok && nonblock_ok {
        print("[TIMERFD] PASS: blocking read ticks=1 elapsed_ms=");
        print_dec(i64::try_from(elapsed_ms).unwrap_or(i64::MAX));
        print(" nonblock=EAGAIN fd=");
        print_dec(i64::from(fd));
        print_char(b'\n');
    } else {
        print("[TIMERFD] FAIL: set=");
        print_dec(i64::from(set_rc));
        print(" read=");
        print_dec(i64::from(n));
        print(" ticks=");
        print_dec(i64::try_from(ticks).unwrap_or(i64::MAX));
        print(" elapsed_ms=");
        print_dec(i64::try_from(elapsed_ms).unwrap_or(i64::MAX));
        print(" close=");
        print_dec(i64::from(close_rc));
        print(" nonblock_rc=");
        print_dec(i64::from(nonblock_rc));
        print_char(b'\n');
    }
}

// ============================================================
// K-00: 用户态 TLS 基址探针
// ============================================================

/// TLS 探针 magic A (父进程) / B (子进程): 值本身无意义, 只用于区分
/// `FS`/`TPIDR_EL0` 当前指向哪一个静态块.
const TLS_MAGIC_A: u64 = 0x544C_5341_0000_0001;
const TLS_MAGIC_B: u64 = 0x544C_5342_0000_0002;

/// TLS 数据块 A — 父进程基址.
///
/// 用 `AtomicU64` 而非可变静态: 块内容恒定, 只需一段 8 字节对齐的可读用户内存;
/// 原子类型同时避免 `static mut` 的引用未定义行为.
static TLS_BLOCK_A: AtomicU64 = AtomicU64::new(TLS_MAGIC_A);
/// TLS 数据块 B — 子进程基址.
static TLS_BLOCK_B: AtomicU64 = AtomicU64::new(TLS_MAGIC_B);

/// 父子交替让出 CPU 并校验 TLS 的轮数.
const TLS_SWITCH_ROUNDS: u32 = 64;

fn tls_addr(block: &AtomicU64) -> u64 {
    core::ptr::from_ref(block) as u64
}

fn tls_set(addr: u64) -> bool {
    arch_prctl(ARCH_SET_FS, addr) == 0
}

fn tls_get() -> Option<u64> {
    let mut base = 0u64;
    if arch_prctl(ARCH_GET_FS, core::ptr::from_mut(&mut base) as u64) == 0 {
        Some(base)
    } else {
        None
    }
}

/// 经硬件 TLS 基址读取偏移 0 的 8 字节 (`x86_64`: `fs:[0]`).
#[cfg(target_arch = "x86_64")]
fn tls_read_word() -> u64 {
    let word: u64;
    // SAFETY: FS 基址由 arch_prctl 指向本进程的探针静态块 (8 字节对齐),
    // 读取偏移 0 的 8 字节不越界; 不使用栈.
    unsafe {
        core::arch::asm!("mov {}, qword ptr fs:[0]", out(reg) word, options(nostack, preserves_flags));
    }
    word
}

/// 经硬件 TLS 基址读取偏移 0 的 8 字节 (aarch64: 先取 `TPIDR_EL0` 再解引用).
#[cfg(target_arch = "aarch64")]
fn tls_read_word() -> u64 {
    let base: u64;
    // SAFETY: `mrs` 只读 TPIDR_EL0 (EL0 可读), 不访问内存.
    unsafe {
        core::arch::asm!("mrs {}, tpidr_el0", out(reg) base, options(nomem, nostack));
    }
    // SAFETY: base 由 arch_prctl 指向本进程 8 字节对齐的探针静态块, 只读一次.
    unsafe { core::ptr::read_volatile(base as *const u64) }
}

/// 用户态 TLS 基址随上下文切换恢复探针 (K-00).
///
/// 覆盖三个运行时判据:
/// 1. `arch_prctl(ARCH_SET_FS)` 立即生效 —— 硬件视图 (`fs:[0]` / `TPIDR_EL0`
///    解引用) 与内核字段回读 (`ARCH_GET_FS`) 同步指向新基址;
/// 2. `fork` 子进程继承父进程 TLS 基址;
/// 3. 父子进程各持不同基址并交替 `sched_yield`, 每次重新被调度后读回的仍是
///    自己的 magic —— 切换漏恢复即读到对方的块 (或基址 0).
///
/// `execve` 清零路径不在本探针内: 本探针不构造 `execve` 目标 (exec 射程由
/// `exec_probe` 单独覆盖); exec 后基址清零的源码面由 host 侧契约测试
/// (`host-tests/tests/tls_base_restore_test.rs`) 锁定.
fn tls_probe() {
    let addr_a = tls_addr(&TLS_BLOCK_A);
    let addr_b = tls_addr(&TLS_BLOCK_B);
    if !tls_set(addr_a) || tls_read_word() != TLS_MAGIC_A || tls_get() != Some(addr_a) {
        println("[TLS] FAIL: arch_prctl(ARCH_SET_FS) 未立即生效");
        return;
    }
    println("[TLS] SET/GET ok (hardware base effective immediately)");

    let child = fork();
    if child == 0 {
        tls_child_probe(addr_a, addr_b);
    }
    let Ok(child_pid) = i32::try_from(child) else {
        println("[TLS] FAIL: fork 返回值超出 i32");
        return;
    };

    let mut parent_ok = true;
    for _ in 0..TLS_SWITCH_ROUNDS {
        sched_yield();
        if tls_read_word() != TLS_MAGIC_A || tls_get() != Some(addr_a) {
            parent_ok = false;
            break;
        }
    }
    let mut status = 0i32;
    let reaped = wait_pid_status(child_pid, &mut status);
    let child_ok = reaped == i64::from(child_pid) && status == 0;
    if parent_ok && child_ok {
        println("[TLS] PASS: fork inherit + cross-process switch isolation");
    } else {
        print("[TLS] FAIL: parent_ok=");
        print_dec(i64::from(parent_ok));
        print(" reaped=");
        print_dec(reaped);
        print(" status=");
        print_dec(i64::from(status));
        print_char(b'\n');
    }
}

/// 子进程侧: 校验 fork 继承 → 切换到自己的基址 → 与父进程交替后仍稳定.
fn tls_child_probe(addr_a: u64, addr_b: u64) -> ! {
    if tls_read_word() != TLS_MAGIC_A || tls_get() != Some(addr_a) {
        println("[TLS] FAIL: fork 子进程未继承父进程 TLS");
        proc_exit(2);
    }
    if !tls_set(addr_b) || tls_read_word() != TLS_MAGIC_B || tls_get() != Some(addr_b) {
        println("[TLS] FAIL: 子进程切换 TLS 基址未生效");
        proc_exit(3);
    }
    for _ in 0..TLS_SWITCH_ROUNDS {
        sched_yield();
        if tls_read_word() != TLS_MAGIC_B || tls_get() != Some(addr_b) {
            println("[TLS] FAIL: 子进程 TLS 在上下文切换后被覆盖");
            proc_exit(4);
        }
    }
    println("[TLS] child B base stable across context switches");
    proc_exit(0);
}

// ============================================================
// K-07a: 线程组运行时探针 (clone / 每线程 TLS / futex / join / exit_group / tgkill)
// ============================================================

/// 探针创建的线程数.
const THREAD_COUNT: usize = 3;
/// 每线程用户栈字节数 (16 字节对齐满足 `clone` 的对齐校验).
const THREAD_STACK_BYTES: usize = 4096;
/// 线程探针整条腿的等待时间预算 (毫秒).
///
/// 限界按 `CLOCK_MONOTONIC` 墙钟时间计, 不按轮次计: 轮次与真实耗时在宿主超订
/// 下脱钩 (同一计数在空载与满载下跨越的时间差几个数量级), 会把"宿主调度慢"
/// 误判为判据失败. 正常路径的等待是毫秒级, 预算只作兜底, 且必须小于
/// `qemu_boot_test.sh` 的单次启动超时 (25s), 保证失败时 `[THREAD] FAIL` 能落地.
const THREAD_WAIT_BUDGET_MS: u64 = 5_000;
/// `FUTEX_WAIT_BITSET` 到期时内核的返回码 (`-ETIMEDOUT`, Linux errno 110).
const FUTEX_ETIMEDOUT: i64 = -110;
/// 每线程 TLS magic 基址 —— 第 `i` 个线程读到 `BASE + i` 才算 `CLONE_SETTLS` 生效.
const THREAD_TLS_MAGIC_BASE: u64 = 0x7130_0000_0000_0000;
/// `exit_group` 腿的组退出码.
const GROUP_EXIT_CODE: i32 = 7;
/// `wait4` 写回的 `wstatus` (`exit_code << 8`, 无信号位).
const GROUP_EXIT_WSTATUS: i32 = GROUP_EXIT_CODE << 8;

/// 线程自检位: TLS 基址命中自己的块.
const PROOF_TLS: u32 = 1;
/// 线程自检位: 睡在 `THREAD_RELEASE` 上被父线程唤醒.
const PROOF_WAKE: u32 = 2;

/// 线程 `clone` 标志: D4 决策的完整 posix 线程语义组合.
///
/// 内核以 `tls != 0` 判定 `CLONE_SETTLS` (K-00 记录的立场), 故本位与 `tls` 实参
/// 同时给出; `CLONE_PARENT_SETTID` / `CLONE_CHILD_SETTID` / `CLONE_CHILD_CLEARTID`
/// 让 TID 回填与 join 路径都在真机上一次走完.
const THREAD_CLONE_FLAGS: u64 = CLONE_VM
    | CLONE_THREAD
    | CLONE_SIGHAND
    | CLONE_FILES
    | CLONE_FS
    | CLONE_SETTLS
    | CLONE_PARENT_SETTID
    | CLONE_CHILD_SETTID
    | CLONE_CHILD_CLEARTID;

/// 线程用户栈 (整块落 `.bss`, 由 ELF 装载按 `p_memsz` 整页置零).
///
/// 必须带内部可变性: 无 `UnsafeCell` 的不可变 `static` 会被 rustc 归入 `.rodata`,
/// 而 aarch64 的 `.rodata` 段不带 `PF_W` ⇒ 装载成只读页, 子线程首次压栈即触发
/// level-3 权限错误 (`x86_64` 的链接脚本把 `.rodata` 并入可写 `PT_LOAD`, 故同形代码
/// 在两架构表现不一致 —— 判据以两架构都真跑为准).
#[repr(C, align(16))]
struct ThreadStack(UnsafeCell<[u8; THREAD_STACK_BYTES]>);

// SAFETY: 每个 `ThreadStack` 实例只服务一条线程 (下标即线程号, helper 栈独立成块),
// 内核保证不同时调度两条共用同一栈的线程; `Sync` 仅为让整块可放进 `static`
// —— 共享的只是地址, 写入方始终是该栈所属的那条线程.
unsafe impl Sync for ThreadStack {}

/// 每线程独立用户栈.
static THREAD_STACKS: [ThreadStack; THREAD_COUNT] =
    [const { ThreadStack(UnsafeCell::new([0u8; THREAD_STACK_BYTES])) }; THREAD_COUNT];
/// 每线程 TLS 块 (偏移 0 放 magic), 父线程在 clone 前写入 `BASE + idx`.
static THREAD_TLS: [AtomicU64; THREAD_COUNT] = [const { AtomicU64::new(0) }; THREAD_COUNT];
/// 每线程经硬件 TLS 基址读回的首字 (失败时定位读到了谁的块).
static THREAD_TLS_SEEN: [AtomicU64; THREAD_COUNT] = [const { AtomicU64::new(0) }; THREAD_COUNT];
/// `CLONE_CHILD_SETTID` 回填地址; 线程退出时内核写 0 并 futex 唤醒 (join 依据).
static THREAD_TID: [AtomicU32; THREAD_COUNT] = [const { AtomicU32::new(0) }; THREAD_COUNT];
/// `CLONE_PARENT_SETTID` 回填地址.
static THREAD_PTID: [AtomicI32; THREAD_COUNT] = [const { AtomicI32::new(0) }; THREAD_COUNT];
/// 线程自报 `gettid`.
static THREAD_SELF_TID: [AtomicI64; THREAD_COUNT] = [const { AtomicI64::new(0) }; THREAD_COUNT];
/// 线程自报 `getpid` (应恒等于组长 tgid).
static THREAD_SELF_PID: [AtomicU64; THREAD_COUNT] = [const { AtomicU64::new(0) }; THREAD_COUNT];
/// 线程自检位图 (join 之后由父线程读取).
static THREAD_PROOF: [AtomicU32; THREAD_COUNT] = [const { AtomicU32::new(0) }; THREAD_COUNT];
/// 已成功创建的线程数 (仅父线程写, 失败路径据此放行并 join 已建线程).
static THREAD_SPAWNED: AtomicU32 = AtomicU32::new(0);
/// 报到计数: 线程递增并唤醒父线程 (线程 → 父方向的 futex 往返).
static THREAD_PROGRESS: AtomicU32 = AtomicU32::new(0);
/// 放行标志: 父线程置 1 并唤醒全部线程 (父 → 线程方向).
static THREAD_RELEASE: AtomicU32 = AtomicU32::new(0);

/// S1 `set_tid_address` 腿的线程 clone 标志: 只建共享地址空间的普通线程,
/// 不携带 `CLONE_CHILD_CLEARTID` —— 清零必须由 `set_tid_address` 登记驱动.
const TIDCLEAR_CLONE_FLAGS: u64 = CLONE_VM | CLONE_THREAD | CLONE_SIGHAND | CLONE_FILES | CLONE_FS;
/// 好指针腿的用户栈.
static TIDCLEAR_STACK: ThreadStack =
    const { ThreadStack(UnsafeCell::new([0u8; THREAD_STACK_BYTES])) };
/// 好指针腿的清零目标; 初始值非 0, 线程写入自己的 TID 以证明共享地址空间可见.
static TIDCLEAR_GOOD: AtomicU32 = AtomicU32::new(u32::MAX);
/// 好指针腿已登记并上报 TID.
static TIDCLEAR_GOOD_READY: AtomicU32 = AtomicU32::new(0);
/// 好指针腿放行退出.
static TIDCLEAR_GOOD_RELEASE: AtomicU32 = AtomicU32::new(0);

/// `exit_group` 腿的 helper 线程栈 (子进程私有副本).
static GROUP_HELPER_STACK: ThreadStack =
    const { ThreadStack(UnsafeCell::new([0u8; THREAD_STACK_BYTES])) };
/// helper 的 `CLONE_CHILD_SETTID` / `CLONE_PARENT_SETTID` 槽.
static GROUP_HELPER_TID: AtomicU32 = AtomicU32::new(0);
static GROUP_HELPER_PTID: AtomicI32 = AtomicI32::new(0);
/// helper 的上核报到标志.
static GROUP_HELPER_READY: AtomicU32 = AtomicU32::new(0);
/// helper 的沉睡字: 值恒为 0, 只能被组退出路径 (SIGKILL + unblock) 打断.
static GROUP_HOLD: AtomicU32 = AtomicU32::new(0);

/// 线程组运行时探针 (K-07a) 的判据汇总入口.
///
/// 两条腿串成六个运行时判据: 线程腿覆盖 `clone` 建线程与 TID 回填、每线程独立
/// TLS、`gettid`/`getpid` 身份、`tgkill`/`kill` 的 `sig == 0` 存在性探测、futex
/// 双向往返与 `CLONE_CHILD_CLEARTID` join; 组退出腿覆盖 `exit_group` 终止整个
/// 线程组 (含睡在 futex 上的兄弟线程) 后由父进程按 `code << 8` 收割.
///
/// 任一腿失败即打印 `[THREAD] FAIL: <判据>` 并继续启动 (不 `proc_exit`),
/// 使单点失败不掩盖其余探针读数.
fn thread_probe() {
    // 两条腿共用同一个绝对截止时刻: 探针总等待时间有界, 不随判据条数累加.
    let Some(deadline) = wait_deadline() else {
        // 单调时钟不可用时无法建立时间限界: 如实判失败, 不伪装成"等到超时".
        thread_fail("clock", -1);
        return;
    };
    match thread_leg(deadline) {
        Ok(tgid) => match group_exit_leg(deadline) {
            Ok(()) => {
                print("[THREAD] PASS: clone+per-thread TLS+tid/tgid+futex+join+exit_group (tgid=");
                print_dec(tgid);
                print_char(b')');
                print_char(b'\n');
            }
            Err((tag, code)) => thread_fail(tag, code),
        },
        Err((tag, code)) => thread_fail(tag, code),
    }
}

/// D7 S1: `set_tid_address` 退出清理集成探针.
///
/// 好指针腿: 线程在共享地址空间登记 `TIDCLEAR_GOOD`, 报到后等父线程放行;
/// 退出时内核必须写 0 并 futex 唤醒父线程. 坏指针腿: fork 子进程把只读
/// `.text` 地址登记为 `clear_child_tid`, 入口仍返回 TID, 但退出清理必须静默
/// 跳过, 不能以裸 store 触发内核写保护 #PF.
fn tidclear_probe() {
    let Some(deadline) = wait_deadline() else {
        tidclear_fail("clock", -1);
        return;
    };
    match tidclear_leg(deadline) {
        Ok(()) => println("[TIDCLEAR] PASS: set_tid_address clear+wake, readonly target silent"),
        Err((tag, code)) => tidclear_fail(tag, code),
    }
}

/// 失败出口: 与 `[THREAD]` 同口径, 整行一次写出, 缺 `[TIDCLEAR] PASS` 即判红.
fn tidclear_fail(tag: &'static str, code: i64) {
    let mut buf = [0u8; 96];
    let mut pos = 0usize;
    append_bytes(&mut buf, &mut pos, b"[TIDCLEAR] FAIL: ");
    append_bytes(&mut buf, &mut pos, tag.as_bytes());
    append_bytes(&mut buf, &mut pos, b" code=");
    append_dec(&mut buf, &mut pos, code);
    append_bytes(&mut buf, &mut pos, b"\n");
    let _ = fs_write(1, &buf[..pos]);
}

/// S1 两条腿的实现; 失败返回 (判据标签, 实测读数).
fn tidclear_leg(deadline: u64) -> Result<(), (&'static str, i64)> {
    // 清零目标初值非 0, 子线程先写自己的 TID 证明共享地址空间; 退出时归零.
    TIDCLEAR_GOOD.store(u32::MAX, Ordering::Release);
    TIDCLEAR_GOOD_READY.store(0, Ordering::Release);
    TIDCLEAR_GOOD_RELEASE.store(0, Ordering::Release);

    let good = unsafe {
        // SAFETY: 栈顶取自本进程 BSS 的 16 字节对齐静态块; 不请求 TID 回填,
        // 两个 TID 指针传 null; 入口/参数经被调用者保存寄存器偷渡.
        clone_thread(
            TIDCLEAR_CLONE_FLAGS,
            thread_stack_top(&TIDCLEAR_STACK),
            core::ptr::null_mut(),
            core::ptr::null_mut(),
            0,
            tidclear_good_thread,
            deadline,
        )
    };
    if good <= 0 {
        return Err(("clone-good", good));
    }
    if !futex_wait_until(&TIDCLEAR_GOOD_READY, |v| v == 1, deadline) {
        return Err((
            "good-ready",
            i64::from(TIDCLEAR_GOOD_READY.load(Ordering::Acquire)),
        ));
    }
    let good_tid = u32::try_from(good).map_err(|_| ("good-tid-range", good))?;
    let seen = TIDCLEAR_GOOD.load(Ordering::Acquire);
    if seen != good_tid {
        return Err(("good-set", i64::from(seen)));
    }
    TIDCLEAR_GOOD_RELEASE.store(1, Ordering::Release);
    let _ = futex_wake(&TIDCLEAR_GOOD_RELEASE, 1);
    if !futex_wait_until(&TIDCLEAR_GOOD, |v| v == 0, deadline) {
        return Err((
            "good-clear",
            i64::from(TIDCLEAR_GOOD.load(Ordering::Acquire)),
        ));
    }

    // 坏指针腿: fork 子进程把只读 `.text` 地址登记为 clear_child_tid. 入口不
    // 校验可写性, 必须返回 TID; 退出清理必须经 userptr 判据识别不可写并跳过,
    // 不能以裸 store 触发内核写保护 #PF. 子进程是独立线程组, 父进程 wait4 的
    // 正常退出状态就是退出清理走完的证据.
    let bad = fork();
    if bad == 0 {
        let tid = gettid();
        let bad_ptr = tidclear_probe as *const () as u64;
        let rc = set_tid_address(bad_ptr as *mut u32);
        proc_exit(if rc == tid { 0 } else { 3 });
    }
    let bad_pid = i32::try_from(bad).map_err(|_| ("bad-fork", bad.cast_signed()))?;
    let mut status = 0i32;
    let reaped = wait_pid_status(bad_pid, &mut status);
    if reaped != i64::from(bad_pid) {
        return Err(("bad-wait", reaped));
    }
    if status != 0 {
        return Err(("bad-exit", i64::from(status)));
    }
    Ok(())
}

/// 好指针腿线程体: 登记共享清零字, 写入自己的 TID, 报到后等放行退出.
extern "C" fn tidclear_good_thread(deadline: u64) {
    let tid = gettid();
    let rc = set_tid_address(u32_slot_ptr(&TIDCLEAR_GOOD));
    if rc == tid
        && let Ok(tid_u32) = u32::try_from(tid)
    {
        TIDCLEAR_GOOD.store(tid_u32, Ordering::Release);
    }
    TIDCLEAR_GOOD_READY.store(1, Ordering::Release);
    let _ = futex_wake(&TIDCLEAR_GOOD_READY, 1);
    let _ = futex_wait_until(&TIDCLEAR_GOOD_RELEASE, |v| v != 0, deadline);
    proc_exit(0);
}

/// 失败出口: `tag` 定位判据, `code` 携带该判据的实测读数 (TID / 位图 / 退出码).
///
/// 整行在栈缓冲内拼好后只发一次 `fs_write`: 控制台写的错误返回值被 `print`
/// 忽略, 分段打印时被瞬时失败吞掉的恰好可能是 tag 那段, 留下
/// `[THREAD] FAIL:  code=0` 这类无从判因的证据; 单次写入使失败行要么完整落地,
/// 要么整行缺失 (后者由启动断言缺 `[THREAD] PASS` 暴露).
fn thread_fail(tag: &'static str, code: i64) {
    let mut buf = [0u8; 96];
    let mut pos = 0usize;
    append_bytes(&mut buf, &mut pos, b"[THREAD] FAIL: ");
    append_bytes(&mut buf, &mut pos, tag.as_bytes());
    append_bytes(&mut buf, &mut pos, b" code=");
    append_dec(&mut buf, &mut pos, code);
    append_bytes(&mut buf, &mut pos, b"\n");
    let _ = fs_write(1, &buf[..pos]);
}

/// 截断式追加字节: 失败行远小于缓冲容量, 正常路径不触发截断.
fn append_bytes(buf: &mut [u8], pos: &mut usize, src: &[u8]) {
    let n = src.len().min(buf.len() - *pos);
    buf[*pos..*pos + n].copy_from_slice(&src[..n]);
    *pos += n;
}

/// 十进制追加 `i64` (负数带 `-` 前缀), 供单次写入的失败行拼装.
fn append_dec(buf: &mut [u8], pos: &mut usize, val: i64) {
    let mut digits = [0u8; 20];
    let mut i = digits.len();
    let mut v = val.unsigned_abs();
    loop {
        i -= 1;
        digits[i] = b'0' + u8::try_from(v % 10).expect("末位十进制数字必在 u8 范围");
        v /= 10;
        if v == 0 {
            break;
        }
    }
    if val < 0 {
        append_bytes(buf, pos, b"-");
    }
    append_bytes(buf, pos, &digits[i..]);
}

/// 线程腿: 建 N 线程 → 校验身份 / TLS / 信号探测 → 放行 → join.
///
/// 单腿判据:
/// 1. `clone(CLONE_THREAD|...)` 建线程并回填 `CLONE_PARENT_SETTID` /
///    `CLONE_CHILD_SETTID`;
/// 2. 每线程独立 TLS (`CLONE_SETTLS` → `fs:[0]` / `TPIDR_EL0` 读到自己的 magic);
/// 3. 线程身份: `gettid` 逐线程唯一且不等于 tgid, `getpid` 恒等于组长 tgid;
/// 4. `tgkill`/`kill` 的 `sig == 0` 存在性探测 (活 TID 返 0, 越界 TID 返负);
/// 5. futex 双向往返 (线程唤醒父线程 + 父线程唤醒全部线程) 与
///    `CLONE_CHILD_CLEARTID` join (退出写 0 + 唤醒).
///
/// 组退出判据 (`exit_group` 终止整组) 由 [`group_exit_leg`] 承担. 全部等待以
/// 传入的绝对截止时刻为时间上界: 失败只打印 FAIL, 绝不挂死启动.
fn thread_leg(deadline: u64) -> Result<i64, (&'static str, i64)> {
    let tgid = getpid();
    let Ok(tgid_i64) = i64::try_from(tgid) else {
        return Err(("tgid-range", -1));
    };
    // D2: 组长线程的数值 TID 即 tgid.
    let leader_tid = gettid();
    if leader_tid != tgid_i64 || leader_tid <= 0 {
        return Err(("leader-tid-ne-tgid", leader_tid));
    }
    // 单线程期写入每线程 TLS 块内容 (clone 之后无人改写).
    for (idx, blk) in THREAD_TLS.iter().enumerate() {
        blk.store(
            THREAD_TLS_MAGIC_BASE.wrapping_add(idx as u64),
            Ordering::Release,
        );
    }

    let checked = thread_spawn_checks(tgid, tgid_i64, leader_tid, deadline);
    // 已创建的线程睡在 THREAD_RELEASE 上: 不放行会一直阻塞到 init 退出, 掩盖后续
    // 探针的读数, 故无论判据是否通过都执行放行 + join.
    let joined = thread_release_and_join(deadline);
    // join 之后才可读线程自检位图: 线程退出前最后一个动作是落盘 proof.
    // 按位与聚合 —— 任一线程缺任一判据即与期望掩码不符.
    let mut proof_seen = PROOF_TLS | PROOF_WAKE;
    for slot in &THREAD_PROOF {
        proof_seen &= slot.load(Ordering::Acquire);
    }
    checked?;
    joined?;
    if proof_seen != PROOF_TLS | PROOF_WAKE {
        return Err(("thread-proof", i64::from(proof_seen)));
    }
    Ok(tgid_i64)
}

/// 建线程 + 线程侧判据校验 (TID 回填、报到、身份、TLS、信号探测).
///
/// `deadline` 是整条腿共用的绝对截止时刻 (单调时钟毫秒).
fn thread_spawn_checks(
    tgid: u64,
    tgid_i64: i64,
    leader_tid: i64,
    deadline: u64,
) -> Result<(), (&'static str, i64)> {
    let mut tids = [0i64; THREAD_COUNT];
    for (idx, stack) in THREAD_STACKS.iter().enumerate() {
        let ptid = i32_slot_ptr(&THREAD_PTID[idx]);
        let ctid = u32_slot_ptr(&THREAD_TID[idx]);
        let rc = unsafe {
            // SAFETY: 栈顶取自本进程 BSS 的 16 字节对齐静态块 (内核按 16 字节校验);
            // 两个 TID 指针指向本进程私有原子槽 (与 `u32`/`i32` 布局一致);
            // TLS 基址指向本进程 `.data` 的 8 字节块; entry/arg 经被调用者保存
            // 寄存器偷渡, 子分支在汇编块内直接跳入 trampoline.
            clone_thread(
                THREAD_CLONE_FLAGS,
                thread_stack_top(stack),
                ptid,
                ctid,
                core::ptr::from_ref(&THREAD_TLS[idx]) as u64,
                thread_body,
                idx as u64,
            )
        };
        if rc <= 0 {
            return Err(("clone", rc));
        }
        // CLONE_PARENT_SETTID 由内核在父上下文同步回填: clone 返回即必须可见,
        // 这条判据不依赖新线程是否已拿到 CPU. (CLONE_CHILD_SETTID 按子侧语义
        // 在报到握手之后校验, 见下方.)
        let parent_tid = i64::from(THREAD_PTID[idx].load(Ordering::Acquire));
        if parent_tid != rc {
            return Err(("settid", parent_tid));
        }
        tids[idx] = rc;
        let created = u32::try_from(idx + 1).unwrap_or(u32::MAX);
        THREAD_SPAWNED.store(created, Ordering::Release);
    }

    // 全部线程报到 (父线程被子线程的 futex_wake 唤醒 —— 线程 → 父方向往返).
    let want = u32::try_from(THREAD_COUNT).unwrap_or(u32::MAX);
    if !futex_wait_until(&THREAD_PROGRESS, |v| v >= want, deadline) {
        return Err((
            "progress",
            i64::from(THREAD_PROGRESS.load(Ordering::Acquire)),
        ));
    }

    // 线程侧上报: CHILD_SETTID 回填、gettid 与 clone 返回值一致、getpid 恒等于
    // tgid、TLS 读到自己的块.
    //
    // CHILD_SETTID 按 Linux 语义由子侧在返回用户态前落盘, 故判据放在子线程已
    // 上核报到之后 —— 父线程的即时读取不再参与这条判据, 两项 SETTID 各成独立
    // 判据 (任一失败可凭 tag 区分是父侧回填还是子侧回填).
    for (idx, &tid) in tids.iter().enumerate() {
        let child_tid = i64::from(THREAD_TID[idx].load(Ordering::Acquire));
        if child_tid != tid {
            return Err(("child-settid", child_tid));
        }
        if THREAD_SELF_TID[idx].load(Ordering::Acquire) != tid {
            return Err(("gettid-mismatch", tid));
        }
        if THREAD_SELF_PID[idx].load(Ordering::Acquire) != tgid {
            return Err(("getpid-not-tgid", tid));
        }
        let expect = THREAD_TLS_MAGIC_BASE.wrapping_add(idx as u64);
        let seen = THREAD_TLS_SEEN[idx].load(Ordering::Acquire);
        if seen != expect {
            return Err(("tls-cross-thread", i64::try_from(seen).unwrap_or(i64::MAX)));
        }
        // TID 逐线程唯一且不占用组长 tgid.
        if tid <= 0 || tid == tgid_i64 || tid == leader_tid {
            return Err(("tid-is-tgid", tid));
        }
        for &other in &tids[idx + 1..] {
            if other == tid {
                return Err(("tid-duplicated", tid));
            }
        }
    }

    signal_probe(tgid_i64, &tids, leader_tid)
}

/// 放行全部线程并逐个 join (`CLONE_CHILD_CLEARTID` 写 0 + futex 唤醒).
fn thread_release_and_join(deadline: u64) -> Result<(), (&'static str, i64)> {
    let spawned = usize::try_from(THREAD_SPAWNED.load(Ordering::Acquire)).unwrap_or(0);
    THREAD_RELEASE.store(1, Ordering::Release);
    let _ = futex_wake(&THREAD_RELEASE, u32::try_from(spawned).unwrap_or(u32::MAX));
    for slot in THREAD_TID.iter().take(spawned) {
        if !futex_wait_until(slot, |v| v == 0, deadline) {
            return Err(("join-timeout", i64::from(slot.load(Ordering::Acquire))));
        }
    }
    Ok(())
}

/// `sig == 0` 存在性探测: 组内活 TID 全部返 0, 越界 TID 返负, `kill(tgid, 0)` 返 0.
fn signal_probe(tgid_i64: i64, tids: &[i64], leader_tid: i64) -> Result<(), (&'static str, i64)> {
    let Ok(tgid) = i32::try_from(tgid_i64) else {
        return Err(("tgid-range", tgid_i64));
    };
    let Ok(leader_i32) = i32::try_from(leader_tid) else {
        return Err(("tid-range", leader_tid));
    };
    if tgkill(tgid, leader_i32, 0) != 0 {
        return Err(("tgkill-leader", -1));
    }
    for &tid in tids {
        let Ok(tid_i32) = i32::try_from(tid) else {
            return Err(("tid-range", tid));
        };
        if tgkill(tgid, tid_i32, 0) != 0 {
            return Err(("tgkill-thread", tid));
        }
    }
    // 越界 TID: 进程表必不命中, 返 `-ESRCH`.
    if tgkill(tgid, i32::MAX, 0) >= 0 {
        return Err(("tgkill-bogus", i64::from(i32::MAX)));
    }
    // 组定向 `kill(tgid, 0)`: 按 tgid 定位线程组, 存在性探测返 0.
    let rc = i64::from(kill(tgid, 0));
    if rc != 0 {
        return Err(("kill-tgid", rc));
    }
    Ok(())
}

/// 单调时钟毫秒读数; `clock_gettime(CLOCK_MONOTONIC)` 失败时返回 `None`.
fn monotonic_ms() -> Option<u64> {
    let mut ts = Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    if clock_gettime(CLOCK_MONOTONIC, &mut ts) != 0 {
        return None;
    }
    let sec = u64::try_from(ts.tv_sec).ok()?;
    let nsec = u64::try_from(ts.tv_nsec).ok()?;
    Some(sec.saturating_mul(1_000).saturating_add(nsec / 1_000_000))
}

/// 以当前单调时刻为起点建立等待截止时刻; 时钟不可用时返回 `None`.
fn wait_deadline() -> Option<u64> {
    monotonic_ms().map(|now| now.saturating_add(THREAD_WAIT_BUDGET_MS))
}

/// 有界等待原子字满足判据: 每轮先按当前值入睡, 值已变则内核返 `-EAGAIN`
/// 即刻重判 —— 覆盖"唤醒发生在读取与入睡之间"的竞态, 不空转也不挂死.
///
/// 上界是绝对截止时刻而非轮次计数: 轮次与真实耗时在宿主超订下脱钩, 同一计数
/// 在空载与满载下跨越的时间差几个数量级. 截止时刻与宿主调度速度无关 —— 宿主
/// 再慢也只是等待变长, 不会让判据提前失效; 时钟读不到时按失败处理 (无法建立
/// 时间上界, 不伪装成"等到超时").
///
/// 入睡用 `FUTEX_WAIT_BITSET` 把同一截止时刻交给内核: 对端线程若中途消失且
/// 不再唤醒, 内核仍在截止时刻兜底唤醒本线程. 无超时的 `FUTEX_WAIT` 不够 ——
/// 本线程会永久睡在等待字上, 用户态截止检查根本没有机会执行.
fn futex_wait_until(word: &AtomicU32, done: impl Fn(u32) -> bool, deadline: u64) -> bool {
    loop {
        if done(word.load(Ordering::Acquire)) {
            return true;
        }
        if monotonic_ms().is_none_or(|now| now >= deadline) {
            return false;
        }
        let cur = word.load(Ordering::Acquire);
        if done(cur) {
            return true;
        }
        let ts = deadline_timespec(deadline);
        if futex_wait_bitset(word, cur, &ts) == FUTEX_ETIMEDOUT {
            // 内核确认截止时刻已过: 做最后一次值判定后按超时收尾, 不再入睡.
            return done(word.load(Ordering::Acquire));
        }
    }
}

/// 截止毫秒 → `CLOCK_MONOTONIC` 绝对 `Timespec` (与 `monotonic_ms` 同一时基).
fn deadline_timespec(deadline_ms: u64) -> Timespec {
    Timespec {
        tv_sec: i64::try_from(deadline_ms / 1_000).unwrap_or(i64::MAX),
        tv_nsec: i64::try_from((deadline_ms % 1_000).saturating_mul(1_000_000)).unwrap_or(0),
    }
}

/// 第 `idx` 个线程的栈顶 (栈向低地址生长, 顶地址即 16 字节对齐的块尾).
fn thread_stack_top(stack: &ThreadStack) -> u64 {
    let base = core::ptr::from_ref(stack).cast::<u8>() as u64;
    base.wrapping_add(THREAD_STACK_BYTES as u64)
}

/// 取原子 `u32` 槽的裸指针 (`AtomicU32` 与 `u32` 布局一致, 交内核直写).
fn u32_slot_ptr(cell: &AtomicU32) -> *mut u32 {
    core::ptr::from_ref(cell).cast_mut().cast::<u32>()
}

/// 取原子 `i32` 槽的裸指针 (同上).
fn i32_slot_ptr(cell: &AtomicI32) -> *mut i32 {
    core::ptr::from_ref(cell).cast_mut().cast::<i32>()
}

/// 线程体: 自检 TLS → 上报 tid/pid → 报到并唤醒父线程 → 有界等待放行.
///
/// 全程不打印: 线程共享父进程的 fd 表, 并发写会交错, 结论只落原子槽由父线程汇总.
/// 返回即落入 `thread_trampoline` 的 `proc_exit(0)` —— 只结束本线程, 不动整组.
extern "C" fn thread_body(raw_idx: u64) {
    let Some(idx) = usize::try_from(raw_idx).ok().filter(|i| *i < THREAD_COUNT) else {
        return;
    };
    // 1) CLONE_SETTLS 生效: 硬件 TLS 基址指向**本线程**的块.
    let seen = tls_read_word();
    THREAD_TLS_SEEN[idx].store(seen, Ordering::Release);
    let expect = THREAD_TLS_MAGIC_BASE.wrapping_add(raw_idx);
    let mut proof = if seen == expect { PROOF_TLS } else { 0 };
    // 2) 身份上报.
    THREAD_SELF_TID[idx].store(gettid(), Ordering::Release);
    THREAD_SELF_PID[idx].store(getpid(), Ordering::Release);
    // 3) 报到 + 唤醒等待本计数的父线程.
    THREAD_PROGRESS.fetch_add(1, Ordering::AcqRel);
    let _ = futex_wake(&THREAD_PROGRESS, 1);
    // 4) 有界等待父线程放行 (父 → 线程方向的 futex 往返).
    //
    // 子线程自建截止时刻: 与父线程同一个单调时钟, 但起点是本线程拿到 CPU 的
    // 时刻 —— 宿主调度慢只会推迟起点, 不会缩短本线程的等待预算.
    if wait_deadline().is_some_and(|d| futex_wait_until(&THREAD_RELEASE, |v| v != 0, d)) {
        proof |= PROOF_WAKE;
    }
    THREAD_PROOF[idx].store(proof, Ordering::Release);
}

/// `exit_group` 腿: fork 子进程 → 子进程起一个睡死在 futex 上的 helper →
/// 子进程组长 `exit_group(7)` → 父进程按 `7 << 8` 收割整个线程组.
///
/// 收割按 `WNOHANG` + 1ms 睡眠轮询到整条探针的截止时刻为止: 组退出本身是
/// 内核路径, 阻塞式 `wait4` 在组内线程异常滞留时会把启动挂死.
fn group_exit_leg(deadline: u64) -> Result<(), (&'static str, i64)> {
    let child = fork();
    if child == 0 {
        group_child_body(deadline);
    }
    let Ok(child_pid) = i32::try_from(child) else {
        return Err(("fork-range", -1));
    };
    let mut status = 0i32;
    loop {
        let reaped = wait_pid_status_nohang(child_pid, &mut status);
        if reaped == i64::from(child_pid) {
            break;
        }
        if reaped != 0 {
            return Err(("reap", reaped));
        }
        // 时钟读不到 ≠ 截止到期: 分开报因, 否则失败证据只剩 code=0,
        // 无法区分"等待超时"与"时间限界失效".
        let Some(now) = monotonic_ms() else {
            return Err(("clock-lost", -1));
        };
        if now >= deadline {
            return Err(("reap-timeout", 0));
        }
        let pause = Timespec {
            tv_sec: 0,
            tv_nsec: 1_000_000,
        };
        let _ = nanosleep(&pause);
    }
    if status != GROUP_EXIT_WSTATUS {
        return Err(("group-exit-status", i64::from(status)));
    }
    Ok(())
}

/// 组退出腿的子进程侧 (不返回).
fn group_child_body(deadline: u64) -> ! {
    let rc = unsafe {
        // SAFETY: helper 栈是子进程私有 BSS 块 (fork 已复制地址空间), 16 字节对齐;
        // 两个 TID 指针指向本进程私有原子槽; `tls = 0` 表示不设新基址 (内核按
        // `tls != 0` 判定 CLONE_SETTLS, 故本线程继承组长的 TLS 基址).
        clone_thread(
            THREAD_CLONE_FLAGS,
            thread_stack_top(&GROUP_HELPER_STACK),
            i32_slot_ptr(&GROUP_HELPER_PTID),
            u32_slot_ptr(&GROUP_HELPER_TID),
            0,
            group_helper_body,
            0,
        )
    };
    if rc <= 0 {
        proc_exit(2);
    }
    // 等 helper 真正上核报到 (有界), 确保 exit_group 面对的是一个活着的兄弟线程.
    // 报到超时即如实以专属退出码退出: 父进程会在 `group-exit-status` 读到它,
    // 不必伪装成"组退出失败"而掩盖握手超时本身.
    if !futex_wait_until(&GROUP_HELPER_READY, |v| v != 0, deadline) {
        proc_exit(3);
    }
    exit_group(GROUP_EXIT_CODE);
}

/// 组退出腿的 helper 线程体: 报到后睡在 `GROUP_HOLD` 上 —— 该字永不变为 1,
/// 唯一能把本线程搬回运行队列的是 `exit_group` 的组退出路径 (置 SIGKILL + unblock).
extern "C" fn group_helper_body(_arg: u64) {
    GROUP_HELPER_READY.store(1, Ordering::Release);
    let _ = futex_wake(&GROUP_HELPER_READY, 1);
    // 无超时: 本线程唯一合法的唤醒源是组退出路径; 若在此限时返回, 组退出判据
    // 就失去"退出时仍有兄弟线程睡在 futex 上"的前提.
    loop {
        let cur = GROUP_HOLD.load(Ordering::Acquire);
        let _ = futex_wait(&GROUP_HOLD, cur);
    }
}

// ============================================================
// A-10: 返回用户态信号投递探针 (svc 出口 + IRQ 出口)
// ============================================================

/// 探针信号: `SIGTERM` (默认动作 Term, 装 handler 后可控).
const SIG_PROBE_SIGNUM: i32 = 15;
/// IRQ 腿自旋线程的兜底轮数: 信号应在毫秒级到达, 该上界只防回归时挂死.
const SIG_SPIN_LIMIT: u64 = 400_000_000;

/// handler 命中计数 (svc 腿 1 次 + IRQ 腿 1 次, 只增).
static SIG_HITS: AtomicU32 = AtomicU32::new(0);
/// IRQ 腿线程已进入纯用户自旋 (不发起任何 syscall).
static SIG_SPIN_READY: AtomicU32 = AtomicU32::new(0);
/// IRQ 腿线程已观察到 handler 命中并退出自旋.
static SIG_SPIN_DONE: AtomicU32 = AtomicU32::new(0);
/// 自旋进度读数 (每 4096 圈刷新): `spin-done` 超时用它区分「线程没上核」与
/// 「线程在跑但信号没投递」。
static SIG_SPIN_TICKS: AtomicU64 = AtomicU64::new(0);
/// IRQ 腿线程栈 (落 `.bss`, 必须有内部可变性, 理由见 `ThreadStack`).
static SIG_THREAD_STACK: ThreadStack =
    const { ThreadStack(UnsafeCell::new([0u8; THREAD_STACK_BYTES])) };
/// `CLONE_CHILD_SETTID` / `CLONE_CHILD_CLEARTID` 槽 (join 依据).
static SIG_THREAD_TID: AtomicU32 = AtomicU32::new(0);
/// `CLONE_PARENT_SETTID` 槽.
static SIG_THREAD_PTID: AtomicI32 = AtomicI32::new(0);

/// 信号 handler: 只做计数, 返回后经 trampoline (`rt_sigreturn`) 回到原指令.
///
/// 两架构的 handler 入口约定由内核 `UserFrame::enter_handler` 收口:
/// 首参数 = signum (`rdi` / `x0`), 返回地址分别走栈槽 / `x30` (LR).
extern "C" fn sig_probe_handler(_signum: i32) {
    SIG_HITS.fetch_add(1, Ordering::AcqRel);
}

/// A-10 运行时探针: 两腿串成两条返回用户态路径的投递判据.
///
/// - **svc 腿**: 自身定向 `tgkill(SIGTERM)` —— 信号必须在 tgkill 的系统调用
///   返回用户态前投递, handler 返回经 `rt_sigreturn` 恢复, 调用点继续执行;
/// - **IRQ 腿**: 起一条纯用户自旋的兄弟线程 (全程不发起 syscall), 父线程定向
///   `tgkill` 该 TID —— 唯一投递窗口是定时器中断的 EL0 出口.
///
/// 失败打印单行 `[SIG] FAIL: <tag> code=<读数>` 并继续启动; 两腿全过才打印
/// `[SIG] PASS`, 供 QEMU fail-closed 断言.
fn sig_probe() {
    let Some(deadline) = wait_deadline() else {
        sig_fail("clock", -1);
        return;
    };
    match sig_probe_impl(deadline) {
        Ok(()) => println("[SIG] PASS: svc-return + irq-exit handler delivery"),
        Err((tag, code)) => sig_fail(tag, code),
    }
}

/// 探针主体; 两腿共用同一条绝对截止时刻 (毫秒).
fn sig_probe_impl(deadline: u64) -> Result<(), (&'static str, i64)> {
    let tgid = getpid();
    let leader = gettid();
    let (Ok(tgid_i32), Ok(leader_i32)) = (i32::try_from(tgid), i32::try_from(leader)) else {
        return Err(("id-range", -1));
    };
    // 装 handler: 内核 ABI 的 act 是单值 u64 (handler 地址);
    // 经裸指针中转, 避免函数项直接转整数 (clippy `fn_to_numeric_cast`).
    let rc = rt_sigaction(SIG_PROBE_SIGNUM, sig_probe_handler as *const () as u64);
    if rc != 0 {
        return Err(("sigaction", rc));
    }

    // ── 腿1: svc 出口投递 ──
    // 信号在 tgkill 返回用户态前被投递; handler 返回后 `rt_sigreturn` 恢复
    // 现场, 本线程从 tgkill 的返回点继续 —— 返回码仍是 0.
    let rc = tgkill(tgid_i32, leader_i32, SIG_PROBE_SIGNUM);
    if rc != 0 {
        return Err(("tgkill-svc", rc));
    }
    let hits = SIG_HITS.load(Ordering::Acquire);
    if hits != 1 {
        return Err(("svc-hits", i64::from(hits)));
    }

    // ── 腿2: IRQ 出口投递 ──
    let child = unsafe {
        // SAFETY: 栈取自本进程 BSS 的 16 字节对齐静态块; TID 指针指向本进程
        // 私有原子槽; `tls = 0` 表示不设新基址 (内核按 `tls != 0` 判定).
        clone_thread(
            THREAD_CLONE_FLAGS,
            thread_stack_top(&SIG_THREAD_STACK),
            i32_slot_ptr(&SIG_THREAD_PTID),
            u32_slot_ptr(&SIG_THREAD_TID),
            0,
            sig_irq_body,
            0,
        )
    };
    if child <= 0 {
        return Err(("clone", child));
    }
    let Ok(spin_tid) = i32::try_from(child) else {
        return Err(("tid-range", child));
    };
    // 等自旋线程上核: 该线程不发起任何 syscall, 只能由父线程轮询.
    loop {
        if SIG_SPIN_READY.load(Ordering::Acquire) != 0 {
            break;
        }
        if monotonic_ms().is_none_or(|now| now >= deadline) {
            return Err(("spin-ready", -1));
        }
        delay_ms(1);
    }
    let ticks_at_send = SIG_SPIN_TICKS.load(Ordering::Acquire);
    let rc = tgkill(tgid_i32, spin_tid, SIG_PROBE_SIGNUM);
    if rc != 0 {
        return Err(("tgkill-irq", rc));
    }
    // 等目标线程观察到命中并退出自旋 (证明 handler 在中断出口被投递). 用 futex
    // 阻塞而不是轮询: 父线程忙轮询会与自旋目标抢同一颗核, 使「线程没上核」与
    // 「信号没投递」两种失效分不开 (K-07a 的 futex 往返已证明阻塞等待可用).
    if !futex_wait_until(&SIG_SPIN_DONE, |v| v != 0, deadline) {
        // 区分两种「handler 没跑」: 自旋计数在动 ⇒ 线程在核上但信号没投递;
        // 计数冻结 ⇒ 线程根本没再上核 (调度侧饿死), 投递点无从执行.
        let tag = if SIG_SPIN_TICKS.load(Ordering::Acquire) > ticks_at_send {
            "spin-live"
        } else {
            "spin-starved"
        };
        return Err((tag, i64::from(SIG_HITS.load(Ordering::Acquire))));
    }
    let hits = SIG_HITS.load(Ordering::Acquire);
    if hits != 2 {
        return Err(("irq-hits", i64::from(hits)));
    }
    // join: `CLONE_CHILD_CLEARTID` 在退出时清零 TID 槽并唤醒.
    if !futex_wait_until(&SIG_THREAD_TID, |v| v == 0, deadline) {
        return Err((
            "join-timeout",
            i64::from(SIG_THREAD_TID.load(Ordering::Acquire)),
        ));
    }
    Ok(())
}

/// IRQ 腿线程体: 纯用户自旋 (不发起 syscall), handler 命中后退出并落 DONE.
extern "C" fn sig_irq_body(_arg: u64) {
    SIG_SPIN_READY.store(1, Ordering::Release);
    let mut i: u64 = 0;
    while SIG_HITS.load(Ordering::Acquire) < 2 && i < SIG_SPIN_LIMIT {
        i = i.wrapping_add(1);
        if i.is_multiple_of(4_096) {
            SIG_SPIN_TICKS.store(i, Ordering::Release);
        }
        core::hint::spin_loop();
    }
    SIG_SPIN_DONE.store(1, Ordering::Release);
    let _ = futex_wake(&SIG_SPIN_DONE, 1);
}

/// 失败出口: 单次写入整行 (理由同 [`thread_fail`]).
fn sig_fail(tag: &'static str, code: i64) {
    let mut buf = [0u8; 96];
    let mut pos = 0usize;
    append_bytes(&mut buf, &mut pos, b"[SIG] FAIL: ");
    append_bytes(&mut buf, &mut pos, tag.as_bytes());
    append_bytes(&mut buf, &mut pos, b" code=");
    append_dec(&mut buf, &mut pos, code);
    append_bytes(&mut buf, &mut pos, b"\n");
    let _ = fs_write(1, &buf[..pos]);
}

// ============================================================
// K-07b 批2: execve 运行时探针 (envp 传递 + FsContext cwd/root 解析)
// ============================================================

/// `cwd` 腿标记: 子进程先 `chdir("/opt/edgine-test/bin")`, 再以**相对路径** `exectest` 执行.
const EXEC_LEG_CWD: &[u8] = b"cwd";
/// `root` 腿标记: 子进程先 `chroot("/opt/edgine-test/bin")`, 再以**视图绝对路径** `/exectest` 执行.
const EXEC_LEG_ROOT: &[u8] = b"root";

/// execve 运行时探针: 两条腿各自 fork 子进程完成视图切换 + exec, 父进程按
/// `wstatus == 0` 判定. 载荷 `exectest` 在自身进程内校验 argc/argv、envp 与
/// cwd (判据写侧见 `src/user/exectest/src/main.rs`).
///
/// - `cwd` 腿: 只有相对路径按进程 `FsContext.cwd` 解析成 `/opt/edgine-test/bin/exectest` 才成功;
/// - `root` 腿: 只有视图绝对路径按进程 `FsContext.root` 前缀解析成 `/opt/edgine-test/bin/exectest`
///   才成功.
///
/// 任一腿失败打印 `[EXEC] FAIL` 并继续启动 (与网络探针同口径), 两条腿全过才
/// 打印 `[EXEC] PASS`.
///
/// A-14: 两腿的靶子 `/opt/edgine-test/bin/exectest` 只来自 boot-module cpio, 载体缺失时根是空
/// ramfs ⇒ 按设计不可能成功. 故先自检载体, 无载体打印 `[EXEC] SKIP:
/// no carrier` 并跳过两腿 —— 否则三行「预期失败」与真回归在日志里同形.
fn exec_probe() {
    if !carrier_present() {
        println("[EXEC] SKIP: no carrier");
        return;
    }
    let cwd_ok = exec_leg(EXEC_LEG_CWD);
    let root_ok = exec_leg(EXEC_LEG_ROOT);
    if cwd_ok && root_ok {
        println("[EXEC] PASS: cwd+root argv+envp");
    } else {
        print("[EXEC] FAIL: cwd=");
        print_dec(i64::from(cwd_ok));
        print(" root=");
        print_dec(i64::from(root_ok));
        print_char(b'\n');
    }
}

/// 载体自检: 两腿最终解析到的都是真实路径 `/opt/edgine-test/bin/exectest`, 该文件在不在即可
/// 判定载体 (boot-module cpio 解包) 是否就位. 用 `open` 而非 `stat` ——
/// 用户态没有 stat 包装, 且 `open` 走的正是两腿要验证的那套路径解析.
///
/// SIMPLIFIED: 只判能否打开, 不校验常规文件位与 x 位; 影响面: 载体存在但权限
/// 坏时本函数判「有载体」, 两腿照样打印 `[EXEC] FAIL` (失败信号仍会暴露);
/// 何时需扩展: 需要区分 ENOENT 与 EACCES 两类载体故障时给用户态补 stat 包装.
fn carrier_present() -> bool {
    file_present(b"/opt/edgine-test/bin/exectest\0")
}

/// 单腿: fork → 子进程切换 FS 视图并 exec → 父进程收割按 `wstatus` 判定.
fn exec_leg(leg: &'static [u8]) -> bool {
    let child = fork();
    if child == 0 {
        exec_leg_child(leg);
    }
    let Ok(pid) = i32::try_from(child) else {
        return false;
    };
    let mut status = 0i32;
    let reaped = wait_pid_status(pid, &mut status);
    reaped == i64::from(pid) && status == 0
}

/// W-7 探针载荷路径: 只来自 initramfs cpio (`opt/edgine-test/share/hello.wasm`)。
const WASM_PROBE_PATH: &[u8] = b"/opt/edgine-test/share/hello.wasm\0";

/// W-7/P4 进程级 wasm 载体端到端探针: fork → execve(/opt/edgine-test/share/hello.wasm) → 父进程收割.
///
/// 判据 = 子进程 `wstatus == 0`: 只有 exec 识别 `\0asm` 并装载用户态 wasmi 运行时
/// `/bin/wasmrun`、由它把模块跑到正常结束, 退出码才为 0. 任一环节断裂都会落到
/// 非 0 (子进程侧 exec 失败统一 `proc_exit(3)`, 运行时失败 `proc_exit(1)`).
///
/// A-14 同口径: 载荷只来自 boot-module cpio, 载体缺失时自检后打印
/// `[WASM] SKIP: no carrier`, 避免「无载体导致的预期失败」与真回归同形。
fn wasm_probe() {
    if !file_present(WASM_PROBE_PATH) {
        println("[WASM] SKIP: no carrier");
        return;
    }
    let child = fork();
    if child == 0 {
        let argv: [*const u8; 2] = [WASM_PROBE_PATH.as_ptr().cast::<u8>(), core::ptr::null()];
        let _ = proc_exec(WASM_PROBE_PATH, &argv, &[]);
        proc_exit(3);
    }
    let Ok(pid) = i32::try_from(child) else {
        println("[WASM] FAIL: fork");
        return;
    };
    let mut status = 0i32;
    let reaped = wait_pid_status(pid, &mut status);
    if reaped == i64::from(pid) && status == 0 {
        println("[WASM] PASS: exec+run");
    } else {
        println("[WASM] FAIL: status");
    }
}

/// P1 wasmi stdio demo 载荷路径: 只来自 initramfs cpio (`opt/edgine-test/share/hello_wasi.wasm`).
const WASMI_PROBE_PATH: &[u8] = b"/opt/edgine-test/share/hello_wasi.wasm\0";

/// P1 用户态 wasmi stdio demo 探针: fork → `execve(hello_wasi.wasm)` → 父进程收割.
///
/// 与 [`wasm_probe`] 的区别: 载荷是 wasi-sdk 编译的真实工具链模块 (最小 WASI 子集
/// `fd_write` + `proc_exit`), 经用户态 wasmi 桩 wasmrun 解释执行, `fd_write` 翻译到
/// `write` syscall, "hello from wasmi" 直达串口. 本探针**事实报告**子进程退出码
/// (`[WASMI] exit=N`), 不判 PASS/FAIL —— 由专项 QEMU 腿 (`scripts/wasmi_boot_test.sh`)
/// 消费 `exit=0` + stdio 输出. exec 派发只读 `/bin/wasmrun` (P4 后为唯一路径),
/// 故 stdio 输出必出自 wasmi (证明力来自运行时本身, 非载荷不兼容).
fn wasmi_probe() {
    if !file_present(WASMI_PROBE_PATH) {
        println("[WASMI] SKIP: no carrier");
        return;
    }
    let child = fork();
    if child == 0 {
        let argv: [*const u8; 2] = [WASMI_PROBE_PATH.as_ptr().cast::<u8>(), core::ptr::null()];
        let _ = proc_exec(WASMI_PROBE_PATH, &argv, &[]);
        proc_exit(3);
    }
    let Ok(pid) = i32::try_from(child) else {
        println("[WASMI] exit=fork");
        return;
    };
    let mut status = 0i32;
    let reaped = wait_pid_status(pid, &mut status);
    if reaped == i64::from(pid) {
        // 成功行必须单次写出: `exit=` 与数字分两次 write 会被内核日志插进中间,
        // 使 QEMU 腿的 `\[WASMI\] exit=0` 判据偶发失配.
        if status == 0 {
            println("[WASMI] exit=0");
        } else {
            print("[WASMI] exit=");
            print_dec(i64::from(status));
            print_char(b'\n');
        }
    } else {
        println("[WASMI] exit=reap");
    }
}

/// P3 WASI 覆盖探针路径: 只来自 initramfs cpio (`opt/edgine-test/share/wasi_p3.wasm`).
const WASI_P3_PROBE_PATH: &[u8] = b"/opt/edgine-test/share/wasi_p3.wasm\0";

/// P3 WASI 覆盖探针: fork → execve(`wasi_p3.wasm`) → 父进程事实报告退出码.
///
/// 与 [`wasmi_probe`] 同形, 但载荷覆盖 P2 未在真机跑过的入口 (`fd_allocate` /
/// `fd_advise` / `fd_renumber` / `fd_dup` / `path_filestat_set_times` /
/// `fd_prestat_*`) 与错误分支; 载荷自身打印 `P3 done fails=N`, 专项腿同时断言
/// 该行与 `exit=0`.
fn wasi_p3_probe() {
    if !file_present(WASI_P3_PROBE_PATH) {
        println("[WASMI-P3] SKIP: no carrier");
        return;
    }
    let child = fork();
    if child == 0 {
        let argv: [*const u8; 2] = [WASI_P3_PROBE_PATH.as_ptr().cast::<u8>(), core::ptr::null()];
        let _ = proc_exec(WASI_P3_PROBE_PATH, &argv, &[]);
        proc_exit(3);
    }
    let Ok(pid) = i32::try_from(child) else {
        println("[WASMI-P3] exit=fork");
        return;
    };
    let mut status = 0i32;
    let reaped = wait_pid_status(pid, &mut status);
    if reaped == i64::from(pid) {
        // 成功行同样必须单次写出, 避免 `exit=` 与 `0` 被内核日志拆开.
        if status == 0 {
            println("[WASMI-P3] exit=0");
        } else {
            print("[WASMI-P3] exit=");
            print_dec(i64::from(status));
            print_char(b'\n');
        }
    } else {
        println("[WASMI-P3] exit=reap");
    }
}

/// D5/D6 动态 musl 载体路径: `/opt/edgine-test/bin/dyntest` 由 initramfs 带入；`x86_64` 的
/// `PT_INTERP` 指向 `/lib/ld-musl-x86_64.so.1`，aarch64 指向
/// `/lib/ld-musl-aarch64.so.1`，二者 `NEEDED` 均为对应架构的 `libc.musl-*`.
const DYN_PROBE_PATH: &[u8] = b"/opt/edgine-test/bin/dyntest\0";

/// D5 动态 musl 真运行探针: fork → `execve(/opt/edgine-test/bin/dyntest)` → 父进程按 wstatus 判定.
///
/// 载荷是真实带 `PT_INTERP` 的动态 PIE; 子进程退出码 0 只可能在解释器完成
/// 装载、libc 完成符号解析并跑到 `exit(0)` 时出现. 载荷缺失 (非 x86 归档) 时
/// 打印 SKIP, 不让无载体与真回归同形.
fn dyn_probe() {
    if !file_present(DYN_PROBE_PATH) {
        println("[DYN] SKIP: no carrier");
        return;
    }
    let child = fork();
    if child == 0 {
        // x86_64 的 hello_dyn 无参数；aarch64 复用 Alpine busybox 作为外部程序
        // 证明腿，argv 传 applet + 固定文案，输出与 x86 同形.
        #[cfg(target_arch = "x86_64")]
        let argv: [*const u8; 2] = [DYN_PROBE_PATH.as_ptr().cast::<u8>(), core::ptr::null()];
        #[cfg(target_arch = "aarch64")]
        let argv: [*const u8; 4] = [
            // busybox 以 argv[0] 的 basename 选择 applet；execve 的是
            // `/opt/edgine-test/bin/dyntest`，但这里必须伪装成 multicall 入口名，argv[1]
            // 才会被当作 applet 参数（宿主 qemu-user 同口径实测）.
            c"/opt/edgine-test/bin/busybox".as_ptr().cast::<u8>(),
            c"echo".as_ptr().cast::<u8>(),
            c"hello dynamic musl".as_ptr().cast::<u8>(),
            core::ptr::null(),
        ];
        let rc = proc_exec(DYN_PROBE_PATH, &argv, &[]);
        print("[DYN] child exec rc=");
        print_dec(rc);
        print_char(b'\n');
        proc_exit(3);
    }
    let Ok(pid) = i32::try_from(child) else {
        println("[DYN] FAIL: fork");
        return;
    };
    let mut status = 0i32;
    let reaped = wait_pid_status(pid, &mut status);
    if reaped == i64::from(pid) && status == 0 {
        println("[DYN] PASS: dynamic musl execve");
    } else {
        print("[DYN] FAIL: status=");
        print_dec(i64::from(status));
        print(" reap=");
        print_dec(reaped);
        print_char(b'\n');
    }
}

/// LC-1-a: `/opt/edgine-test/bin/musl_pthread` 是真实 musl 动态 pthread 探针；子进程自己打印
/// `[COMPAT] MUSL PTHREAD PASS`，父进程只按 `wstatus == 0` 判定。载体的创建、
/// join、TLS、mutex、detach 与栈边界断言全部在 musl 用户态内完成，内核侧不
/// 需要知道探针的内部结构；载体缺失时打印 SKIP，不把无载体与真回归同形。
const MUSL_PTHREAD_PATH: &[u8] = b"/opt/edgine-test/bin/musl_pthread\0";

fn musl_pthread_probe() {
    if !file_present(MUSL_PTHREAD_PATH) {
        println("[MUSL] PTHREAD SKIP: no carrier");
        return;
    }
    let child = fork();
    if child == 0 {
        let argv: [*const u8; 2] = [MUSL_PTHREAD_PATH.as_ptr().cast::<u8>(), core::ptr::null()];
        let rc = proc_exec(MUSL_PTHREAD_PATH, &argv, &[]);
        print("[MUSL] PTHREAD child exec rc=");
        print_dec(rc);
        print_char(b'\n');
        proc_exit(3);
    }
    let Ok(pid) = i32::try_from(child) else {
        println("[MUSL] PTHREAD FAIL: fork");
        return;
    };
    let mut status = 0i32;
    let reaped = wait_pid_status(pid, &mut status);
    if reaped == i64::from(pid) && status == 0 {
        println("[MUSL] PTHREAD PASS");
    } else {
        print("[MUSL] PTHREAD FAIL: status=");
        print_dec(i64::from(status));
        print(" reap=");
        print_dec(reaped);
        print_char(b'\n');
    }
}

/// LC-1-b: `/opt/edgine-test/bin/musl_dlopen` 是真实 musl 动态 dlopen 探针，共享对象固定放在
/// `/lib/libdlprobe.so`。子进程自己完成 dlopen/dlsym/缺失符号/dlclose/重装载，
/// 父进程只按 `wstatus == 0` 判定；载体缺失时打印 SKIP。
const MUSL_DLOPEN_PATH: &[u8] = b"/opt/edgine-test/bin/musl_dlopen\0";

fn musl_dlopen_probe() {
    if !file_present(MUSL_DLOPEN_PATH) {
        println("[MUSL] DLOPEN SKIP: no carrier");
        return;
    }
    let child = fork();
    if child == 0 {
        let argv: [*const u8; 2] = [MUSL_DLOPEN_PATH.as_ptr().cast::<u8>(), core::ptr::null()];
        let rc = proc_exec(MUSL_DLOPEN_PATH, &argv, &[]);
        print("[MUSL] DLOPEN child exec rc=");
        print_dec(rc);
        print_char(b'\n');
        proc_exit(3);
    }
    let Ok(pid) = i32::try_from(child) else {
        println("[MUSL] DLOPEN FAIL: fork");
        return;
    };
    let mut status = 0i32;
    let reaped = wait_pid_status(pid, &mut status);
    if reaped == i64::from(pid) && status == 0 {
        println("[MUSL] DLOPEN PASS");
    } else {
        print("[MUSL] DLOPEN FAIL: status=");
        print_dec(i64::from(status));
        print(" reap=");
        print_dec(reaped);
        print_char(b'\n');
    }
}

/// LC-1-d: `/opt/edgine-test/bin/musl_chain` 是真实 musl 动态程序，直接 `NEEDED=libone.so`
/// （默认由 `/lib` 解析），`libone.so` 再 `NEEDED=libtwo.so`（默认由
/// `/usr/lib` 解析）。父进程跑两腿：默认环境期望 101；注入
/// `LD_LIBRARY_PATH=/opt/lc1d/override` 并传 `override` 参数时期望 202
/// （只有一级、二级都从覆盖目录装载才可能得到 202）。两腿都退出 0 才打印
/// `[MUSL] CHAIN PASS`，子程序自行打印默认/覆盖两枚 `[COMPAT]` 标记。
const MUSL_CHAIN_PATH: &[u8] = b"/opt/edgine-test/bin/musl_chain\0";
const MUSL_CHAIN_OVERRIDE_ARG: &[u8] = b"override\0";
const MUSL_CHAIN_OVERRIDE_ENV: &[u8] = b"LD_LIBRARY_PATH=/opt/lc1d/override\0";

fn musl_chain_run(use_override: bool) -> i32 {
    let child = fork();
    if child == 0 {
        let argv: [*const u8; 3] = if use_override {
            [
                MUSL_CHAIN_PATH.as_ptr().cast::<u8>(),
                MUSL_CHAIN_OVERRIDE_ARG.as_ptr().cast::<u8>(),
                core::ptr::null(),
            ]
        } else {
            [
                MUSL_CHAIN_PATH.as_ptr().cast::<u8>(),
                core::ptr::null(),
                core::ptr::null(),
            ]
        };
        let envp: [*const u8; 2] = if use_override {
            [
                MUSL_CHAIN_OVERRIDE_ENV.as_ptr().cast::<u8>(),
                core::ptr::null(),
            ]
        } else {
            [core::ptr::null(), core::ptr::null()]
        };
        let rc = proc_exec(MUSL_CHAIN_PATH, &argv, &envp);
        print("[MUSL] CHAIN child exec rc=");
        print_dec(rc);
        print_char(b'\n');
        proc_exit(3);
    }
    let Ok(pid) = i32::try_from(child) else {
        return -1;
    };
    let mut status = 0i32;
    let reaped = wait_pid_status(pid, &mut status);
    if reaped == i64::from(pid) { status } else { -1 }
}

fn musl_chain_probe() {
    if !file_present(MUSL_CHAIN_PATH) {
        println("[MUSL] CHAIN SKIP: no carrier");
        return;
    }
    let default_status = musl_chain_run(false);
    let override_status = musl_chain_run(true);
    if default_status == 0 && override_status == 0 {
        println("[MUSL] CHAIN PASS");
    } else {
        print("[MUSL] CHAIN FAIL: default=");
        print_dec(i64::from(default_status));
        print(" override=");
        print_dec(i64::from(override_status));
        print_char(b'\n');
    }
}

/// PF-5 / PF-7: `/proc` 用户态端到端探针.
///
/// 覆盖生产 `proc_mount()` 挂上的真实 `/proc`：目录枚举、`version` /
/// `cpuinfo` / `mounts` 静态文本、当前进程 `status` / `cmdline` / `fd` /
/// `comm`，只读与不存在两条负控制，以及 PF-7 三个可写节点的真实读写
/// （写完恢复原值，避免污染后续探针）。跨主体 `cmdline` / `fd` 的权限门由
/// PF-4 host 用例覆盖 —— 启动期只有一个 bootstrap 主体，无法在此制造第二主体。
fn procfs_probe() {
    match procfs_probe_inner() {
        Ok(()) => line(|w| {
            w.s("[PROCFS] PASS: ls+version+cpuinfo+mounts+filesystems+bootcmdline+status+cmdline+fd+neg+writable+self+limits+maps+pidmaps");
        }),
        Err((tag, rc)) => line(|w| {
            w.s("[PROCFS] FAIL: ").s(tag).s(" rc=").d(i64::from(rc));
        }),
    }
}

fn procfs_probe_inner() -> Result<(), (&'static str, i32)> {
    let pid = getpid();
    let pid_i = i64::try_from(pid).map_err(|_| ("pid-range", 0))?;
    let status_path = procfs_pid_path(pid_i, b"/status\0");
    let mut buf = [0u8; 1024];

    let mut pid_needle = [0u8; 32];
    let mut needle_pos = 0usize;
    append_bytes(&mut pid_needle, &mut needle_pos, b"Pid:\t");
    append_dec(&mut pid_needle, &mut needle_pos, pid_i);

    procfs_probe_static(&mut buf)?;
    procfs_probe_process(&status_path, &pid_needle[..needle_pos], &mut buf)?;
    procfs_probe_self(pid_i, &pid_needle[..needle_pos], &mut buf)?;
    procfs_probe_negatives()?;
    procfs_probe_writable(pid_i, &status_path, &mut buf)?;
    procfs_probe_cross_process(&mut buf)?;
    Ok(())
}

/// 1-4：根目录枚举与 `/proc/{version,cpuinfo,mounts}` 静态文本。
fn procfs_probe_static(buf: &mut [u8]) -> Result<(), (&'static str, i32)> {
    // 1. `ls -1 /proc`: 目录游标必须列出静态条目且能正常结束.
    let fd = fs_open(b"/proc\0", O_RDONLY, 0);
    if fd < 0 {
        return Err(("open-proc", fd));
    }
    let mut seen = [false; 6];
    let mut guard = 0u32;
    loop {
        let mut entry = UserDirEntry {
            node: 0,
            file_type: 0,
            name: [0; 256],
        };
        let rc = fs_readdir(fd, &mut entry);
        if rc < 0 {
            let _ = fs_close(fd);
            return Err(("readdir-proc", rc));
        }
        if rc == 0 {
            break;
        }
        guard += 1;
        if guard > 64 {
            let _ = fs_close(fd);
            return Err(("readdir-proc-loop", 0));
        }
        seen[0] |= procfs_name_is(&entry.name, b"version");
        seen[1] |= procfs_name_is(&entry.name, b"cpuinfo");
        seen[2] |= procfs_name_is(&entry.name, b"mounts");
        seen[3] |= procfs_name_is(&entry.name, b"current");
        seen[4] |= procfs_name_is(&entry.name, b"filesystems");
        seen[5] |= procfs_name_is(&entry.name, b"cmdline");
    }
    let _ = fs_close(fd);
    if !seen.iter().all(|v| *v) {
        return Err(("ls-missing", 0));
    }

    // 2. `cat /proc/version`: 真实版本行，不是空文件或固定错误行.
    let n = procfs_read(b"/proc/version\0", buf, "read-version")?;
    if !lc1c_contains(&buf[..n], b"Edgine version") {
        return Err(("version-content", i32::try_from(n).unwrap_or(-1)));
    }

    // 3. `cat /proc/cpuinfo`: 至少由读取函数产出非空内容.
    let n = procfs_read(b"/proc/cpuinfo\0", buf, "read-cpuinfo")?;
    if n == 0 {
        return Err(("cpuinfo-empty", 0));
    }

    // 4. `cat /proc/mounts`: 生产 `/proc` 必须出现在真实挂载表里.
    let n = procfs_read(b"/proc/mounts\0", buf, "read-mounts")?;
    if !lc1c_contains(&buf[..n], b"procfs /proc") {
        return Err(("mounts-missing-proc", 0));
    }

    // 5. `cat /proc/filesystems`: 必须来自真实 FS 注册表，且 nodev 标记生效.
    let n = procfs_read(b"/proc/filesystems\0", buf, "read-filesystems")?;
    if !lc1c_contains(&buf[..n], b"nodev\tprocfs")
        || !lc1c_contains(&buf[..n], b"\tegfs")
        || !lc1c_contains(&buf[..n], b"nodev\tramfs")
    {
        return Err(("filesystems-content", 0));
    }

    // 6. `cat /proc/cmdline`: 必须是引导器原文（含本次启动真实使用的 rdinit），
    // 且不能是"未捕获"说明行.
    let n = procfs_read(b"/proc/cmdline\0", buf, "read-boot-cmdline")?;
    if !lc1c_contains(&buf[..n], b"rdinit=/opt/edgine-test/bin/init-test") {
        return Err(("boot-cmdline-content", 0));
    }
    if lc1c_contains(&buf[..n], b"not captured") {
        return Err(("boot-cmdline-uncaptured", 0));
    }

    Ok(())
}

/// 5-7：当前进程 `status` / `cmdline` / `fd`。
fn procfs_probe_process(
    status_path: &[u8],
    pid_needle: &[u8],
    buf: &mut [u8],
) -> Result<(), (&'static str, i32)> {
    // 5. `cat /proc/<pid>/status`: PID 必须来自当前进程；comm 在装载时按
    // 可执行路径 basename 补齐，测试载荷恒为 `/opt/edgine-test/bin/init-test`，故可直接钉
    // `Name` 的具体值，不再只验字段形状。
    let pid = getpid();
    let pid_i = i64::try_from(pid).map_err(|_| ("pid-range", 0))?;
    let n = procfs_read(status_path, buf, "read-status")?;
    if !lc1c_contains(&buf[..n], b"Name:\t")
        || !lc1c_contains(&buf[..n], b"State:\t")
        || !lc1c_contains(&buf[..n], b"Tgid:\t")
        || !lc1c_contains(&buf[..n], b"Uid:\t")
        || !lc1c_contains(&buf[..n], b"Gid:\t")
    {
        return Err(("status-fields", 0));
    }
    // comm 值校验: 测试载荷由 `/opt/edgine-test/bin/init-test` 装载, basename 应为 init-test.
    if !lc1c_contains(&buf[..n], b"Name:\tinit-test") {
        return Err(("status-name", 0));
    }
    if !lc1c_contains(&buf[..n], pid_needle) {
        return Err(("status-pid", 0));
    }

    // 6. `cat /proc/<pid>/cmdline`: 同主体读取必须成功，且按 ABI 以 NUL 结尾.
    let cmdline_path = procfs_pid_path(pid_i, b"/cmdline\0");
    let n = procfs_read(&cmdline_path, buf, "read-cmdline")?;
    if n == 0 || n > 64 || buf[n - 1] != 0 {
        return Err(("cmdline-shape", 0));
    }

    // 7. `cat /proc/<pid>/fd`: 同主体读取，标准流 fd 必须已登记.
    let fd_path = procfs_pid_path(pid_i, b"/fd\0");
    let n = procfs_read(&fd_path, buf, "read-fd")?;
    if !lc1c_contains(&buf[..n], b"0 ->")
        || !lc1c_contains(&buf[..n], b"1 ->")
        || !lc1c_contains(&buf[..n], b"2 ->")
    {
        return Err(("fd-content", 0));
    }

    Ok(())
}

/// 5b：PF-9 `/proc/self` 符号链接与 `self/<子项>` 别名。
fn procfs_probe_self(
    pid_i: i64,
    pid_needle: &[u8],
    buf: &mut [u8],
) -> Result<(), (&'static str, i32)> {
    let mut linkbuf = [0u8; 32];
    let n = readlink(b"/proc/self\0", &mut linkbuf);
    if n <= 0 {
        return Err(("readlink-self", n));
    }
    let link_len = usize::try_from(n).map_err(|_| ("readlink-self-len", n))?;
    let link = core::str::from_utf8(&linkbuf[..link_len]).map_err(|_| ("readlink-self-utf8", n))?;
    if link.parse::<i64>() != Ok(pid_i) {
        return Err((
            "readlink-self-target",
            i32::try_from(link_len).unwrap_or(-1),
        ));
    }
    let n = procfs_read(b"/proc/self/status\0", buf, "read-self-status")?;
    if !lc1c_contains(&buf[..n], pid_needle) {
        return Err(("self-status-pid", 0));
    }
    let n = procfs_read(b"/proc/self/limits\0", buf, "read-self-limits")?;
    if !lc1c_contains(&buf[..n], b"Max open files")
        || !lc1c_contains(&buf[..n], b"32")
        || !lc1c_contains(&buf[..n], b"unlimited")
    {
        return Err(("self-limits-content", i32::try_from(n).unwrap_or(-1)));
    }

    // PF-12: `/proc/self/maps`。首行是列口径声明（缺 dev 与文件路径两列），
    // 其后必须至少有一行真实映射：以十六进制地址开头、地址后紧跟 `-`。
    // 空表与「仅采集当前进程」两种情形都要判红 —— 前者说明 VMA 快照没接上，
    // 后者说明 pid 解析走到了跨进程分支（`self` 必须解析成当前 pid）。
    let n = procfs_read(b"/proc/self/maps\0", buf, "read-self-maps")?;
    if n == 0 {
        return Err(("self-maps-len", 0));
    }
    if !lc1c_contains(&buf[..n], b"# start-end perms offset inode label") {
        return Err(("self-maps-header", i32::try_from(n).unwrap_or(-1)));
    }
    let Some(nl) = buf[..n].iter().position(|b| *b == b'\n') else {
        return Err(("self-maps-newline", 0));
    };
    let first = buf.get(nl + 1).copied().unwrap_or(0);
    if !first.is_ascii_hexdigit() {
        return Err(("self-maps-empty", i32::try_from(n).unwrap_or(-1)));
    }
    // 截断标记只该在整份文本超单次读上限时出现。init 的 maps 只有几十行，
    // 出现标记就说明上限算错（或标记位置依赖了调用方给的缓冲大小）。
    if lc1c_contains(&buf[..n], "# 截断".as_bytes()) {
        return Err(("self-maps-truncated", i32::try_from(n).unwrap_or(-1)));
    }
    // 每行至少 `start-end` 的 17 字节形态：8 位地址 + `-` + 8 位地址.
    let data = &buf[nl + 1..n];
    if data.len() < 17 || data[8] != b'-' {
        return Err(("self-maps-shape", i32::try_from(n).unwrap_or(-1)));
    }

    Ok(())
}

/// PF-12b：跨进程 maps —— fork 子进程，父进程读 `/proc/<child>/maps`。
///
/// 存活窗口用管道做握手（不是睡固定时长）：子进程先阻塞在管道读端，父进程
/// 读完 maps 后写一个字节放行 —— 否则「读的那一刻子进程刚好已退出」会随机
/// 把判据翻成 `NoSuchProcess`，测出的就不是跨进程快照了。
///
/// 判据：①子进程存活时读到的是它自己的快照（列口径声明 + 首行地址区间）；
/// ②回收后再读必须是 `NoSuchProcess`（-3），既不是空表也不是伪造的映射行。
fn procfs_probe_cross_process(buf: &mut [u8]) -> Result<(), (&'static str, i32)> {
    let mut fds = [0i32; 2];
    let rc = pipe_create(&mut fds);
    if rc != 0 {
        return Err(("xmaps-pipe", rc));
    }
    let (rfd, wfd) = (fds[0], fds[1]);
    let child = fork();
    if child == 0 {
        let _ = fs_close(wfd);
        let mut gate = [0u8; 1];
        let _ = fs_read(rfd, &mut gate);
        proc_exit(0);
    }
    let child_i = i32::try_from(child).map_err(|_| ("xmaps-fork", -1))?;
    let _ = fs_close(rfd);
    let path = procfs_pid_path(i64::from(child_i), b"/maps\0");

    // 读与放行必须相邻：任何提前返回都得先把管道写穿，否则子进程永久阻塞在
    // 读端，整个 init 探针挂死（比一条 FAIL 更难诊断）。
    let read_res = procfs_read(&path, buf, "read-child-maps");
    let _ = fs_write(wfd, &[1u8]);
    let _ = fs_close(wfd);
    let mut status = 0i32;
    let _ = wait_pid_status(child_i, &mut status);

    let n = read_res?;
    if n == 0 {
        return Err(("xmaps-len", 0));
    }
    if !lc1c_contains(&buf[..n], b"# start-end perms offset inode label") {
        return Err(("xmaps-header", i32::try_from(n).unwrap_or(-1)));
    }
    let Some(nl) = buf[..n].iter().position(|b| *b == b'\n') else {
        return Err(("xmaps-newline", 0));
    };
    // 第二行必须是地址区间；说明行（「已退出」/「无用户地址空间」）以 `#` 开头，
    // 这里一并判掉，不必按中文匹配。
    if !buf.get(nl + 1).copied().unwrap_or(0).is_ascii_hexdigit() {
        return Err(("xmaps-not-snapshot", i32::try_from(n).unwrap_or(-1)));
    }

    // 回收后再读：`/proc/<pid>` 目录随进程摘除，`lookup` 拿不到 inode ⇒ ENOENT。
    // 这与 Linux 同口径（`proc_pid_lookup` 对已死 pid 返回 `-ENOENT`；`ESRCH` 只
    // 出现在 ptrace 类路径）。`Gone` 分支对应「open 成功、read 之前进程才退出」的
    // 竞态窗口，端到端里不可稳定复现，不在本探针断言（它由内核单测覆盖）。
    let fd = fs_open(&path, O_RDONLY, 0);
    if fd >= 0 {
        let _ = fs_close(fd);
        return Err(("xmaps-after-exit-opened", fd));
    }
    if fd != -2 {
        return Err(("xmaps-after-exit-errno", fd));
    }
    Ok(())
}

/// 8-9：只读与不存在两条负控制。
fn procfs_probe_negatives() -> Result<(), (&'static str, i32)> {
    // 8. 负控制：写只读 procfs 必须 EROFS，不能静默成功.
    let wfd = fs_open(b"/proc/version\0", O_WRONLY, 0);
    if wfd >= 0 {
        let _ = fs_close(wfd);
        return Err(("write-version-succeeded", wfd));
    }
    if wfd != -30 {
        return Err(("write-version-errno", wfd));
    }

    // 9. 负控制：不存在的条目必须 ENOENT，不能折叠成 EIO.
    let missing = fs_open(b"/proc/no-such-entry\0", O_RDONLY, 0);
    if missing >= 0 {
        let _ = fs_close(missing);
        return Err(("missing-succeeded", missing));
    }
    if missing != -2 {
        return Err(("missing-errno", missing));
    }

    Ok(())
}

/// PF-7：`/proc/<pid>/comm` 与 `/proc/sys/kernel/{hostname,domainname}`
/// 的读初值 → 写 → 读回 → 恢复原值。`O_TRUNC` 与 shell 的 `>` 同形。
fn procfs_probe_writable(
    pid_i: i64,
    status_path: &[u8],
    buf: &mut [u8],
) -> Result<(), (&'static str, i32)> {
    // 10. `/proc/<pid>/comm`：读初值 → 写 `pf7-comm` → 读回 → status
    // 的 `Name` 同步 → 恢复 `init-test`。
    let comm_path = procfs_pid_path(pid_i, b"/comm\0");
    let n = procfs_read(&comm_path, buf, "read-comm")?;
    if n != 10 || &buf[..n] != b"init-test\n" {
        return Err(("comm-initial", i32::try_from(n).unwrap_or(-1)));
    }
    procfs_write_exact(&comm_path, b"pf7-comm\n", "write-comm")?;
    let n = procfs_read(&comm_path, buf, "read-comm-after")?;
    if n != 9 || &buf[..n] != b"pf7-comm\n" {
        return Err(("comm-write-roundtrip", i32::try_from(n).unwrap_or(-1)));
    }
    let n = procfs_read(status_path, buf, "read-status-after-comm")?;
    if !lc1c_contains(&buf[..n], b"Name:\tpf7-comm") {
        return Err(("comm-status-sync", 0));
    }
    procfs_write_exact(&comm_path, b"init-test\n", "restore-comm")?;
    let n = procfs_read(&comm_path, buf, "read-comm-restored")?;
    if n != 10 || &buf[..n] != b"init-test\n" {
        return Err(("comm-restore", i32::try_from(n).unwrap_or(-1)));
    }

    // 11. `/proc/sys/kernel/hostname`：读旧值 → 写 → 读回 → 恢复.
    // 恢复原值，避免影响后续 `uname` / 网络探针。
    let mut old_name = [0u8; 128];
    let old_n = procfs_read(
        b"/proc/sys/kernel/hostname\0",
        &mut old_name,
        "read-hostname",
    )?;
    if old_n == 0 || old_name[old_n - 1] != b'\n' {
        return Err(("hostname-shape", i32::try_from(old_n).unwrap_or(-1)));
    }
    procfs_write_exact(
        b"/proc/sys/kernel/hostname\0",
        b"pf7-host\n",
        "write-hostname",
    )?;
    let n = procfs_read(b"/proc/sys/kernel/hostname\0", buf, "read-hostname-after")?;
    if n != 9 || &buf[..n] != b"pf7-host\n" {
        return Err(("hostname-roundtrip", i32::try_from(n).unwrap_or(-1)));
    }
    procfs_write_exact(
        b"/proc/sys/kernel/hostname\0",
        &old_name[..old_n],
        "restore-hostname",
    )?;

    // 12. `/proc/sys/kernel/domainname`：同上；默认空域名读作 "\n".
    let mut old_domain = [0u8; 128];
    let old_n = procfs_read(
        b"/proc/sys/kernel/domainname\0",
        &mut old_domain,
        "read-domainname",
    )?;
    procfs_write_exact(
        b"/proc/sys/kernel/domainname\0",
        b"pf7.dom\n",
        "write-domainname",
    )?;
    let n = procfs_read(
        b"/proc/sys/kernel/domainname\0",
        buf,
        "read-domainname-after",
    )?;
    if n != 8 || &buf[..n] != b"pf7.dom\n" {
        return Err(("domainname-roundtrip", i32::try_from(n).unwrap_or(-1)));
    }
    procfs_write_exact(
        b"/proc/sys/kernel/domainname\0",
        &old_domain[..old_n],
        "restore-domainname",
    )?;

    Ok(())
}

/// 只读打开并读一次 procfs 小文件；返回字节数.
fn procfs_read(
    path: &[u8],
    buf: &mut [u8],
    tag: &'static str,
) -> Result<usize, (&'static str, i32)> {
    let fd = fs_open(path, O_RDONLY, 0);
    if fd < 0 {
        return Err((tag, fd));
    }
    let n = fs_read(fd, buf);
    let _ = fs_close(fd);
    if n < 0 {
        return Err((tag, n));
    }
    usize::try_from(n).map_err(|_| (tag, n))
}

/// PF-7：以 `O_WRONLY|O_TRUNC` 打开可写 procfs 节点，写入并校验返回字节数.
fn procfs_write_exact(
    path: &[u8],
    data: &[u8],
    tag: &'static str,
) -> Result<(), (&'static str, i32)> {
    let fd = fs_open(path, O_WRONLY | O_TRUNC, 0);
    if fd < 0 {
        return Err((tag, fd));
    }
    let n = fs_write(fd, data);
    let _ = fs_close(fd);
    if n < 0 {
        return Err((tag, n));
    }
    if usize::try_from(n).ok() != Some(data.len()) {
        return Err((tag, n));
    }
    Ok(())
}

/// 拼 `/proc/<pid><suffix>`，suffix 需自带 NUL.
fn procfs_pid_path(pid: i64, suffix: &[u8]) -> [u8; 64] {
    let mut path = [0u8; 64];
    let mut pos = 0usize;
    append_bytes(&mut path, &mut pos, b"/proc/");
    append_dec(&mut path, &mut pos, pid);
    append_bytes(&mut path, &mut pos, suffix);
    path
}

/// 目录项名称与期望值逐字节比较（名称以 NUL 结尾）.
fn procfs_name_is(name: &[u8; 256], want: &[u8]) -> bool {
    let len = name.iter().position(|&b| b == 0).unwrap_or(name.len());
    &name[..len] == want
}

const LC1C_BUSYBOX: &[u8] = b"/opt/edgine-test/bin/busybox\0";
const LC1C_LUA: &[u8] = b"/opt/edgine-test/bin/lua\0";
const LC1C_DIR: &[u8] = b"/tmp/lc1c\0";
const LC1C_SUB: &[u8] = b"/tmp/lc1c/sub\0";
const LC1C_INPUT: &[u8] = b"/tmp/lc1c/input.txt\0";
const LC1C_NESTED: &[u8] = b"/tmp/lc1c/sub/nested.txt\0";
const LC1C_COPY: &[u8] = b"/tmp/lc1c/copy.txt\0";
const LC1C_SH_OUT: &[u8] = b"/tmp/lc1c/sh.out\0";
const LC1C_LS_OUT: &[u8] = b"/tmp/lc1c/ls.out\0";
const LC1C_DEV_LS_OUT: &[u8] = b"/tmp/lc1c/devls.out\0";
const LC1C_GREP_OUT: &[u8] = b"/tmp/lc1c/grep.out\0";
const LC1C_SED_OUT: &[u8] = b"/tmp/lc1c/sed.out\0";
const LC1C_AWK_OUT: &[u8] = b"/tmp/lc1c/awk.out\0";
const LC1C_FIND_OUT: &[u8] = b"/tmp/lc1c/find.out\0";
const LC1C_LUA_OUT: &[u8] = b"/tmp/lc1c/lua.out\0";

/// 把 `&[u8]` 的 NUL 结尾路径/参数转成 execve 指针；调用期间源借用必须存活.
fn lc1c_arg(value: &[u8]) -> *const u8 {
    value.as_ptr().cast::<u8>()
}

fn lc1c_contains(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    if haystack.len() < needle.len() {
        return false;
    }
    let mut offset = 0;
    while offset + needle.len() <= haystack.len() {
        if &haystack[offset..offset + needle.len()] == needle {
            return true;
        }
        offset += 1;
    }
    false
}

/// `ls -i` 输出中至少有一个非零 inode 号；用于回归 `getdents64.d_ino` 不能恒为 0.
fn lc1c_file_has_nonzero_ino(path: &[u8]) -> bool {
    let mut buf = [0u8; 256];
    let Some(len) = lc1c_read(path, &mut buf) else {
        return false;
    };
    let mut i = 0;
    while i < len {
        while i < len && (buf[i] == b' ' || buf[i] == b'\t') {
            i += 1;
        }
        let start = i;
        while i < len && buf[i].is_ascii_digit() {
            i += 1;
        }
        if i > start && buf[start..i].iter().any(|&byte| byte != b'0') {
            return true;
        }
        while i < len && buf[i] != b'\n' {
            i += 1;
        }
        i += 1;
    }
    false
}

fn lc1c_write(path: &[u8], data: &[u8]) -> bool {
    let fd = fs_open(path, O_WRONLY | O_CREAT | O_TRUNC, 0o644);
    if fd < 0 {
        return false;
    }
    let written = fs_write(fd, data);
    let _ = fs_close(fd);
    i32::try_from(data.len()).ok() == Some(written)
}

fn lc1c_read(path: &[u8], out: &mut [u8]) -> Option<usize> {
    let fd = fs_open(path, O_RDONLY, 0);
    if fd < 0 {
        return None;
    }
    let mut total = 0usize;
    while total < out.len() {
        let read = fs_read(fd, &mut out[total..]);
        let Ok(read) = usize::try_from(read) else {
            break;
        };
        if read == 0 {
            break;
        }
        total += read;
    }
    let _ = fs_close(fd);
    Some(total)
}

fn lc1c_file_equals(path: &[u8], expected: &[u8]) -> bool {
    let mut buf = [0u8; 128];
    match lc1c_read(path, &mut buf) {
        Some(len) => &buf[..len] == expected,
        None => false,
    }
}

fn lc1c_file_contains(path: &[u8], needle: &[u8]) -> bool {
    let mut buf = [0u8; 192];
    match lc1c_read(path, &mut buf) {
        Some(len) => lc1c_contains(&buf[..len], needle),
        None => false,
    }
}

/// 执行一个真实用户态程序；可选把 stdout 重定向到 `out_path`.
fn lc1c_run(path: &[u8], argv: &[*const u8], out_path: Option<&[u8]>) -> i32 {
    let child = fork();
    if child == 0 {
        if let Some(path) = out_path {
            let fd = fs_open(path, O_WRONLY | O_CREAT | O_TRUNC, 0o644);
            if fd < 0 {
                proc_exit(90);
            }
            if dup2_fd(fd, 1) != 1 {
                proc_exit(91);
            }
            if fd > 2 {
                let _ = fs_close(fd);
            }
        }
        let _ = proc_exec(path, argv, &[]);
        proc_exit(92);
    }
    let Ok(pid) = i32::try_from(child) else {
        return -1;
    };
    let mut status = 0i32;
    let reaped = wait_pid_status(pid, &mut status);
    if reaped == i64::from(pid) { status } else { -1 }
}

fn lc1c_finish(name: &str, status: i32, ok: bool, out_path: Option<&[u8]>) {
    // 整行单次写: `print` 分三段会被并发内核日志从段间穿入, 门禁整行断言会假红.
    line(|w| {
        w.s("[COMPAT] APP ").s(name);
        if ok {
            w.s(" PASS");
            return;
        }
        w.s(" FAIL rc=").d(i64::from(status));
        if let Some(path) = out_path {
            let mut buf = [0u8; 160];
            if let Some(len) = lc1c_read(path, &mut buf) {
                w.s(" out=");
                for &byte in &buf[..len] {
                    w.c(byte);
                }
            }
        }
    });
}

fn lc1c_setup() -> bool {
    let _ = fs_mkdir(b"/tmp\0");
    let _ = fs_mkdir(LC1C_DIR);
    let _ = fs_mkdir(LC1C_SUB);
    lc1c_write(LC1C_INPUT, b"alpha\nbeta\ngamma\n") && lc1c_write(LC1C_NESTED, b"nested\n")
}

/// devfs 端到端枚举: 生产 `/dev` 必须能列出标准设备.
fn lc1c_devfs_probe() {
    let dev_ls_argv = [
        lc1c_arg(LC1C_BUSYBOX),
        lc1c_arg(b"ls\0"),
        lc1c_arg(b"-1\0"),
        lc1c_arg(b"/dev\0"),
        core::ptr::null(),
    ];
    let status = lc1c_run(LC1C_BUSYBOX, &dev_ls_argv, Some(LC1C_DEV_LS_OUT));
    let ok = status == 0
        && lc1c_file_contains(LC1C_DEV_LS_OUT, b"null")
        && lc1c_file_contains(LC1C_DEV_LS_OUT, b"console")
        && lc1c_file_contains(LC1C_DEV_LS_OUT, b"tty");
    lc1c_finish("devfs", status, ok, Some(LC1C_DEV_LS_OUT));
}

/// LC-1-c: 真实 busybox applet 组与独立 Lua 解释器的组合路径。
///
/// 所有子进程 `stdout` 重定向到 `/tmp/lc1c/*.out`，父进程用 `fs_read` 校验真实
/// 输出；不靠“进程还活着”判绿。每个 applet 单独 `fork/exec`，失败只影响自己的
/// `[COMPAT] APP <name>` 标记。共享文件与目录由父进程在 test rootfs 上建立。
fn lc1c_applet_probe() {
    if !file_present(LC1C_BUSYBOX) || !file_present(LC1C_LUA) {
        println("[COMPAT] APP setup FAIL: carrier missing");
        return;
    }
    if !lc1c_setup() {
        println("[COMPAT] APP setup FAIL: files");
        return;
    }

    // 1. sh: 真实 shell 重定向，输出必须落到文件.
    let sh_script = b"echo shell-ok > /tmp/lc1c/sh.out\0";
    let sh_argv = [
        lc1c_arg(LC1C_BUSYBOX),
        lc1c_arg(b"sh\0"),
        lc1c_arg(b"-c\0"),
        lc1c_arg(sh_script),
        core::ptr::null(),
    ];
    let status = lc1c_run(LC1C_BUSYBOX, &sh_argv, None);
    let ok = status == 0 && lc1c_file_equals(LC1C_SH_OUT, b"shell-ok\n");
    lc1c_finish("sh", status, ok, None);

    // 2. ls: 目录遍历，输出必须同时包含文件与子目录.
    let ls_argv = [
        lc1c_arg(LC1C_BUSYBOX),
        lc1c_arg(b"ls\0"),
        lc1c_arg(b"-1i\0"),
        lc1c_arg(LC1C_DIR),
        core::ptr::null(),
    ];
    let status = lc1c_run(LC1C_BUSYBOX, &ls_argv, Some(LC1C_LS_OUT));
    let ok = status == 0
        && lc1c_file_contains(LC1C_LS_OUT, b"input.txt")
        && lc1c_file_contains(LC1C_LS_OUT, b"sub")
        && lc1c_file_has_nonzero_ino(LC1C_LS_OUT);
    lc1c_finish("ls", status, ok, Some(LC1C_LS_OUT));

    lc1c_devfs_probe();

    // 3. cp: 文件复制，复制结果逐字节等于源.
    let cp_argv = [
        lc1c_arg(LC1C_BUSYBOX),
        lc1c_arg(b"cp\0"),
        lc1c_arg(LC1C_INPUT),
        lc1c_arg(LC1C_COPY),
        core::ptr::null(),
    ];
    let status = lc1c_run(LC1C_BUSYBOX, &cp_argv, None);
    let ok = status == 0 && lc1c_file_equals(LC1C_COPY, b"alpha\nbeta\ngamma\n");
    lc1c_finish("cp", status, ok, None);

    // 4. grep: 行号 + 内容匹配.
    let grep_argv = [
        lc1c_arg(LC1C_BUSYBOX),
        lc1c_arg(b"grep\0"),
        lc1c_arg(b"-n\0"),
        lc1c_arg(b"beta\0"),
        lc1c_arg(LC1C_COPY),
        core::ptr::null(),
    ];
    let status = lc1c_run(LC1C_BUSYBOX, &grep_argv, Some(LC1C_GREP_OUT));
    let ok = status == 0 && lc1c_file_contains(LC1C_GREP_OUT, b"2:beta");
    lc1c_finish("grep", status, ok, Some(LC1C_GREP_OUT));

    // 5. sed: 替换必须真正发生，原词不得残留.
    let sed_expr = b"s/beta/BETA/\0";
    let sed_argv = [
        lc1c_arg(LC1C_BUSYBOX),
        lc1c_arg(b"sed\0"),
        lc1c_arg(sed_expr),
        lc1c_arg(LC1C_COPY),
        core::ptr::null(),
    ];
    let status = lc1c_run(LC1C_BUSYBOX, &sed_argv, Some(LC1C_SED_OUT));
    let ok = status == 0
        && lc1c_file_contains(LC1C_SED_OUT, b"BETA")
        && !lc1c_file_contains(LC1C_SED_OUT, b"beta");
    lc1c_finish("sed", status, ok, Some(LC1C_SED_OUT));

    // 6. awk: 逐行长度求和，三行 5+4+5=14.
    let awk_expr = b"{ n += length($0) } END { print n }\0";
    let awk_argv = [
        lc1c_arg(LC1C_BUSYBOX),
        lc1c_arg(b"awk\0"),
        lc1c_arg(awk_expr),
        lc1c_arg(LC1C_INPUT),
        core::ptr::null(),
    ];
    let status = lc1c_run(LC1C_BUSYBOX, &awk_argv, Some(LC1C_AWK_OUT));
    let ok = status == 0 && lc1c_file_contains(LC1C_AWK_OUT, b"14");
    lc1c_finish("awk", status, ok, Some(LC1C_AWK_OUT));

    // 7. find: 递归目录遍历，命中 sub/nested.txt.
    let find_argv = [
        lc1c_arg(LC1C_BUSYBOX),
        lc1c_arg(b"find\0"),
        lc1c_arg(LC1C_DIR),
        lc1c_arg(b"-name\0"),
        lc1c_arg(b"nested.txt\0"),
        core::ptr::null(),
    ];
    let status = lc1c_run(LC1C_BUSYBOX, &find_argv, Some(LC1C_FIND_OUT));
    let ok = status == 0 && lc1c_file_contains(LC1C_FIND_OUT, b"nested.txt");
    lc1c_finish("find", status, ok, Some(LC1C_FIND_OUT));

    // 8. lua: 独立动态解释器，跑无网络算术/字符串/表脚本.
    let lua_code = b"local s=0; for i=1,10 do s=s+i*i end; assert(s==385); assert(_VERSION=='Lua 5.4'); print('lua-ok '..s)\0";
    let lua_argv = [
        lc1c_arg(LC1C_LUA),
        lc1c_arg(b"-e\0"),
        lc1c_arg(lua_code),
        core::ptr::null(),
    ];
    let status = lc1c_run(LC1C_LUA, &lua_argv, Some(LC1C_LUA_OUT));
    let ok = status == 0 && lc1c_file_contains(LC1C_LUA_OUT, b"lua-ok 385");
    lc1c_finish("lua", status, ok, Some(LC1C_LUA_OUT));
}

/// D6 失败路径: 合法 ELF 头 + 指向不存在解释器的 `PT_INTERP`.
///
/// 期望内核在读取解释器阶段返回 `ENOENT`（-2），子进程打印固定 PASS 后 0 退出；
/// 不得 panic、不得把旧 init 映像当成成功 exec 继续跑. 无载体 (非动态架构)
/// 打印 SKIP，与真回归区分.
const DYN_BAD_INTERP_PATH: &[u8] = b"/opt/edgine-test/bin/dyntest_nointerp\0";

fn dyn_negative_probe() {
    if !file_present(DYN_BAD_INTERP_PATH) {
        println("[DYN] NEG SKIP: no bad-interp carrier");
        return;
    }
    let child = fork();
    if child == 0 {
        let argv: [*const u8; 2] = [DYN_BAD_INTERP_PATH.as_ptr().cast::<u8>(), core::ptr::null()];
        let rc = proc_exec(DYN_BAD_INTERP_PATH, &argv, &[]);
        if rc == -2 {
            println("[DYN] NEG PASS: missing interp -> ENOENT");
            proc_exit(0);
        }
        print("[DYN] NEG FAIL: rc=");
        print_dec(rc);
        print_char(b'\n');
        proc_exit(1);
    }
    let Ok(pid) = i32::try_from(child) else {
        println("[DYN] NEG FAIL: fork");
        return;
    };
    let mut status = 0i32;
    let reaped = wait_pid_status(pid, &mut status);
    if reaped == i64::from(pid) && status == 0 {
        println("[DYN] NEG PASS: bad interp rejected, child survived");
    } else {
        print("[DYN] NEG FAIL: status=");
        print_dec(i64::from(status));
        print(" reap=");
        print_dec(reaped);
        print_char(b'\n');
    }
}

/// D6 扩展失败路径: `PT_INTERP` 存在但不是绝对路径.
///
/// 内核必须在解析 `PT_INTERP` 时返回 `ENOEXEC`（-8），不得退化成静态装载.
/// 载荷由构建期把 `hello_dyn`/`busybox` 的路径首字节改成相对路径派生.
const DYN_BADFMT_PATH: &[u8] = b"/opt/edgine-test/bin/dyntest_badfmt\0";

fn dyn_badfmt_probe() {
    if !file_present(DYN_BADFMT_PATH) {
        println("[DYN] FMT SKIP: no carrier");
        return;
    }
    let child = fork();
    if child == 0 {
        let argv: [*const u8; 2] = [DYN_BADFMT_PATH.as_ptr().cast::<u8>(), core::ptr::null()];
        let rc = proc_exec(DYN_BADFMT_PATH, &argv, &[]);
        if rc == -8 {
            println("[DYN] FMT PASS: relative interp -> ENOEXEC");
            proc_exit(0);
        }
        print("[DYN] FMT FAIL: rc=");
        print_dec(rc);
        print_char(b'\n');
        proc_exit(1);
    }
    let Ok(pid) = i32::try_from(child) else {
        println("[DYN] FMT FAIL: fork");
        return;
    };
    let mut status = 0i32;
    let reaped = wait_pid_status(pid, &mut status);
    if reaped == i64::from(pid) && status == 0 {
        println("[DYN] FMT PASS: malformed interp rejected, child survived");
    } else {
        print("[DYN] FMT FAIL: status=");
        print_dec(i64::from(status));
        print(" reap=");
        print_dec(reaped);
        print_char(b'\n');
    }
}

/// D7 G0: 真实 glibc 动态 `true` 载体路径。`x86_64` 的 `PT_INTERP` 为
/// `/lib64/ld-linux-x86-64.so.2`，`aarch64` 为 `/lib/ld-linux-aarch64.so.1`；
/// 两者 `NEEDED` 均含 `libc.so.6`。
const GLIBC_PROBE_PATH: &[u8] = b"/opt/edgine-test/bin/glibc_true\0";
/// D7 A1: glibc libc 的静态观测路径按架构取 loader 默认搜索目录。
#[cfg(target_arch = "x86_64")]
const GLIBC_LIBC_PATH: &[u8] = b"/lib64/libc.so.6\0";
#[cfg(target_arch = "aarch64")]
const GLIBC_LIBC_PATH: &[u8] = b"/lib/libc.so.6\0";
/// D7 G1: 带 stdout 的真实 glibc 动态 hello 载体路径。
const GLIBC_HELLO_PATH: &[u8] = b"/opt/edgine-test/bin/glibc_hello\0";
/// D7 G2: 原始 `set_tid_address`/`prlimit64`/`rseq` 启动 syscall 探针路径。
const GLIBC_G2_PATH: &[u8] = b"/opt/edgine-test/bin/glibc_g2\0";
/// D7 G3: `clock_gettime`/`gettimeofday`/`time`/`clock_getres` 时间路径探针。
const GLIBC_TIME_PATH: &[u8] = b"/opt/edgine-test/bin/glibc_time\0";
/// D7 G4: glibc `pthread_create`/TLS/`pthread_join` 探针路径。
const GLIBC_PTHREAD_PATH: &[u8] = b"/opt/edgine-test/bin/glibc_pthread\0";
/// D7 C1: clone3 高级字段 (`exit_signal`/`pidfd`/`size`/`set_tid`/`cgroup`) 探针路径。
const GLIBC_CLONE3_PATH: &[u8] = b"/opt/edgine-test/bin/glibc_clone3\0";
/// D7 L1: glibc `dlopen`/`dlsym`/`dlclose` 第二共享对象探针路径。
const GLIBC_DLOPEN_PATH: &[u8] = b"/opt/edgine-test/bin/glibc_dlopen\0";
/// LC-2-a: 静态 glibc 探针路径（无 `PT_INTERP`/`PT_DYNAMIC`，不经动态 loader）。
const GLIBC_STATIC_PATH: &[u8] = b"/opt/edgine-test/bin/glibc_static\0";
/// LC-2-d: 默认路径/`libm`/`libz`/多级 `NEEDED` 探针路径。
const GLIBC_SEARCH_PATH: &[u8] = b"/opt/edgine-test/bin/glibc_search\0";
/// LC-2-d: `DT_RUNPATH` 与 `LD_LIBRARY_PATH` 优先级探针路径。
const GLIBC_RUNPATH_PATH: &[u8] = b"/opt/edgine-test/bin/glibc_runpath\0";
/// LC-2-d: 传统 `DT_RPATH` 优先级探针路径。
const GLIBC_RPATH_PATH: &[u8] = b"/opt/edgine-test/bin/glibc_rpath\0";
/// LC-2-d: 仅命中 `/etc/ld.so.cache` 的库探针路径。
const GLIBC_CACHE_PATH: &[u8] = b"/opt/edgine-test/bin/glibc_cache\0";
/// LC-2-d: loader 自身路径（用于 `--inhibit-cache` 正反对照腿）。
#[cfg(target_arch = "x86_64")]
const GLIBC_LOADER_EXEC_PATH: &[u8] = b"/lib64/ld-linux-x86-64.so.2\0";
#[cfg(target_arch = "aarch64")]
const GLIBC_LOADER_EXEC_PATH: &[u8] = b"/lib/ld-linux-aarch64.so.1\0";
const LC2D_OVERRIDE_ENV: &[u8] = b"LD_LIBRARY_PATH=/opt/lc2d/override\0";
const LC2D_ARG_RUNPATH: &[u8] = b"runpath\0";
const LC2D_ARG_LDPATH: &[u8] = b"ldpath\0";
const LC2D_INHIBIT_CACHE: &[u8] = b"--inhibit-cache\0";

/// D7 G0/G1/G2/G3/G4 glibc 启动探针: fork → `execve` 载体 → 父进程按
/// `wstatus == 0` 判定。`true` 只证明启动链能退出；`hello` 再证明 glibc stdio
/// 能把一行写到串口；`g2` 取证启动 syscall；`time` 判断无 VDSO 时的时间
/// fallback；`pthread` 验证 glibc 线程创建/TLS/加入。载体缺失时逐腿打印
/// SKIP，失败打印状态。
fn glibc_probe() {
    if !file_present(GLIBC_PROBE_PATH)
        && !file_present(GLIBC_HELLO_PATH)
        && !file_present(GLIBC_G2_PATH)
        && !file_present(GLIBC_TIME_PATH)
        && !file_present(GLIBC_PTHREAD_PATH)
        && !file_present(GLIBC_CLONE3_PATH)
        && !file_present(GLIBC_DLOPEN_PATH)
    {
        println("[GLIBC] SKIP: no carrier");
        return;
    }
    // G0 诊断: glibc loader 在映射 libc 前会先 stat/open 共享库; 这两步失败
    // 会直接表现为 "cannot stat shared object". 保留一行 rc 观测, 便于失败定位.
    let mut st = [0u8; 144];
    let stat_rc = userlib::sys::stat_path(GLIBC_LIBC_PATH, &mut st);
    print("[GLIBC] stat libc rc=");
    print_dec(stat_rc);
    let fd = userlib::sys::open(GLIBC_LIBC_PATH, 0, 0);
    print(" fd=");
    print_dec(i64::from(fd));
    let fstat_rc = userlib::sys::fstat_fd(fd, &mut st);
    print(" fstat rc=");
    print_dec(fstat_rc);
    print_char(b'\n');
    let _ = userlib::sys::close(fd);

    if file_present(GLIBC_PROBE_PATH) {
        let _ = glibc_exec(GLIBC_PROBE_PATH, "[GLIBC] PASS: dynamic glibc execve");
    } else {
        println("[GLIBC] SKIP: no true carrier");
    }
    if file_present(GLIBC_HELLO_PATH) {
        let _ = glibc_exec(GLIBC_HELLO_PATH, "[GLIBC] HELLO PASS: dynamic glibc hello");
    } else {
        println("[GLIBC] HELLO SKIP: no carrier");
    }
    if file_present(GLIBC_G2_PATH) {
        let _ = glibc_exec(GLIBC_G2_PATH, "[GLIBC] G2 PASS: startup syscalls");
    } else {
        println("[GLIBC] G2 SKIP: no carrier");
    }
    if file_present(GLIBC_TIME_PATH) {
        let _ = glibc_exec(GLIBC_TIME_PATH, "[GLIBC] TIME PASS: glibc time");
    } else {
        println("[GLIBC] TIME SKIP: no carrier");
    }
    if file_present(GLIBC_PTHREAD_PATH) {
        let _ = glibc_exec(GLIBC_PTHREAD_PATH, "[GLIBC] PTHREAD PASS: glibc pthread");
    } else {
        println("[GLIBC] PTHREAD SKIP: no carrier");
    }
    if file_present(GLIBC_CLONE3_PATH) {
        let _ = glibc_exec(GLIBC_CLONE3_PATH, "[GLIBC] CLONE3 PASS: glibc clone3");
    } else {
        println("[GLIBC] CLONE3 SKIP: no carrier");
    }
    if file_present(GLIBC_DLOPEN_PATH) {
        let _ = glibc_exec(GLIBC_DLOPEN_PATH, "[GLIBC] DLOPEN PASS: glibc dlopen");
    } else {
        println("[GLIBC] DLOPEN SKIP: no carrier");
    }
}

/// 执行一个 glibc 载体并按 0 退出判定；`pass` 是成功行前缀。
fn glibc_exec(path: &[u8], pass: &str) -> bool {
    let child = fork();
    if child == 0 {
        let argv: [*const u8; 2] = [path.as_ptr().cast::<u8>(), core::ptr::null()];
        let rc = proc_exec(path, &argv, &[]);
        print("[GLIBC] child exec rc=");
        print_dec(rc);
        print_char(b'\n');
        proc_exit(3);
    }
    let Ok(pid) = i32::try_from(child) else {
        println("[GLIBC] FAIL: fork");
        return false;
    };
    let mut status = 0i32;
    let reaped = wait_pid_status(pid, &mut status);
    if reaped == i64::from(pid) && status == 0 {
        print(pass);
        print_char(b'\n');
        true
    } else {
        print("[GLIBC] FAIL: status=");
        print_dec(i64::from(status));
        print(" reap=");
        print_dec(reaped);
        print_char(b'\n');
        false
    }
}

/// LC-2-d: 跑一个 glibc 搜索链探针子进程；可选 argv[1] 与覆盖环境
/// `LD_LIBRARY_PATH=/opt/lc2d/override`。返回子进程退出状态（失败 -1）.
fn glibc_search_run(path: &[u8], arg: Option<&[u8]>, use_override_env: bool) -> i32 {
    let child = fork();
    if child == 0 {
        let argv: [*const u8; 3] = match arg {
            Some(a) => [
                path.as_ptr().cast::<u8>(),
                a.as_ptr().cast::<u8>(),
                core::ptr::null(),
            ],
            None => [
                path.as_ptr().cast::<u8>(),
                core::ptr::null(),
                core::ptr::null(),
            ],
        };
        let envp: [*const u8; 2] = if use_override_env {
            [LC2D_OVERRIDE_ENV.as_ptr().cast::<u8>(), core::ptr::null()]
        } else {
            [core::ptr::null(), core::ptr::null()]
        };
        let rc = proc_exec(path, &argv, &envp);
        print("[GLIBC] SEARCH child exec rc=");
        print_dec(rc);
        print_char(b'\n');
        proc_exit(3);
    }
    let Ok(pid) = i32::try_from(child) else {
        return -1;
    };
    let mut status = 0i32;
    let reaped = wait_pid_status(pid, &mut status);
    if reaped == i64::from(pid) { status } else { -1 }
}

/// LC-2-d: 直接以 loader 为可执行文件跑 `--inhibit-cache <program>`.
/// 控制腿跑 `glibc_search` 必须成功（证明直跑 loader 与禁 cache 本身可用）；
/// 负控制腿跑 `glibc_cache` 必须失败（该库只在 cache 中）.
fn glibc_loader_inhibit_cache_run(program: &[u8]) -> i32 {
    let child = fork();
    if child == 0 {
        let argv: [*const u8; 4] = [
            GLIBC_LOADER_EXEC_PATH.as_ptr().cast::<u8>(),
            LC2D_INHIBIT_CACHE.as_ptr().cast::<u8>(),
            program.as_ptr().cast::<u8>(),
            core::ptr::null(),
        ];
        let rc = proc_exec(GLIBC_LOADER_EXEC_PATH, &argv, &[]);
        print("[GLIBC] SEARCH loader exec rc=");
        print_dec(rc);
        print_char(b'\n');
        proc_exit(3);
    }
    let Ok(pid) = i32::try_from(child) else {
        return -1;
    };
    let mut status = 0i32;
    let reaped = wait_pid_status(pid, &mut status);
    if reaped == i64::from(pid) { status } else { -1 }
}

/// LC-2-d: glibc 多库与 loader 搜索链端到端探针.
///
/// 子进程各自打印 `[COMPAT] GLIBC SEARCH <case> PASS`：
///   `DEFAULT/LIBM_Z/MULTI_NEEDED`  `glibc_search`（默认路径）
///   `RUNPATH/LD_LIBRARY_PATH`      `glibc_runpath`（`RUNPATH` 与 env 优先级）
///   `RPATH/RPATH_PRECEDENCE`       `glibc_rpath`（`DT_RPATH` 优先于 env）
///   `CACHE`                        `glibc_cache`（仅 cache 命中）
/// 另用 loader `--inhibit-cache` 做正反对照：禁 cache 跑 `glibc_search` 必须
/// 成功；跑 `glibc_cache` 必须失败，父进程据此打印 `CACHE_MISSING` PASS。
fn glibc_search_probe() {
    if !file_present(GLIBC_SEARCH_PATH) {
        println("[GLIBC] SEARCH SKIP: no carrier");
        return;
    }
    let s_search = glibc_search_run(GLIBC_SEARCH_PATH, None, false);
    let s_runpath = glibc_search_run(GLIBC_RUNPATH_PATH, Some(LC2D_ARG_RUNPATH), false);
    let s_ldpath = glibc_search_run(GLIBC_RUNPATH_PATH, Some(LC2D_ARG_LDPATH), true);
    let s_rpath = glibc_search_run(GLIBC_RPATH_PATH, None, false);
    let s_rpath_ldpath = glibc_search_run(GLIBC_RPATH_PATH, Some(LC2D_ARG_LDPATH), true);
    let s_cache = glibc_search_run(GLIBC_CACHE_PATH, None, false);
    let s_loader_control = glibc_loader_inhibit_cache_run(GLIBC_SEARCH_PATH);
    let s_cache_missing = glibc_loader_inhibit_cache_run(GLIBC_CACHE_PATH);

    let cache_missing_ok = s_cache_missing != 0;
    if cache_missing_ok {
        println("[GLIBC] SEARCH CACHE_MISSING PASS");
    } else {
        println("[GLIBC] SEARCH CACHE_MISSING FAIL: inhibit-cache unexpectedly loaded");
    }
    if s_search == 0
        && s_runpath == 0
        && s_ldpath == 0
        && s_rpath == 0
        && s_rpath_ldpath == 0
        && s_cache == 0
        && s_loader_control == 0
        && cache_missing_ok
    {
        println("[GLIBC] SEARCH PASS");
    } else {
        print("[GLIBC] SEARCH FAIL: search=");
        print_dec(i64::from(s_search));
        print(" runpath=");
        print_dec(i64::from(s_runpath));
        print(" ldpath=");
        print_dec(i64::from(s_ldpath));
        print(" rpath=");
        print_dec(i64::from(s_rpath));
        print(" rpath_ldpath=");
        print_dec(i64::from(s_rpath_ldpath));
        print(" cache=");
        print_dec(i64::from(s_cache));
        print(" loader_control=");
        print_dec(i64::from(s_loader_control));
        print(" cache_missing=");
        print_dec(i64::from(s_cache_missing));
        print_char(b'\n');
    }
}

/// LC-2-c: 发行版 glibc 小型用户态载荷路径。
///
/// 载荷来自 Debian 13 (trixie) 原生包：coreutils 9.7（ls/cat/cp/mv/rm）、
/// bash 5.2、python3.13 最小 stdlib 子集；双架构共用同一探针与验收口径.
const LC2C_LS: &[u8] = b"/opt/edgine-test/bin/ls\0";
const LC2C_CAT: &[u8] = b"/opt/edgine-test/bin/cat\0";
const LC2C_CP: &[u8] = b"/opt/edgine-test/bin/cp\0";
const LC2C_MV: &[u8] = b"/opt/edgine-test/bin/mv\0";
const LC2C_RM: &[u8] = b"/opt/edgine-test/bin/rm\0";
const LC2C_BASH: &[u8] = b"/opt/edgine-test/bin/bash\0";
const LC2C_PYTHON: &[u8] = b"/usr/bin/python3.13\0";
const LC2C_DIR: &[u8] = b"/tmp/lc2c\0";
const LC2C_INPUT: &[u8] = b"/tmp/lc2c/input.txt\0";
const LC2C_COPY: &[u8] = b"/tmp/lc2c/copy.txt\0";
const LC2C_MOVED: &[u8] = b"/tmp/lc2c/moved.txt\0";
const LC2C_BASH_OUT: &[u8] = b"/tmp/lc2c/bash.out\0";
const LC2C_LS_OUT: &[u8] = b"/tmp/lc2c_ls.out\0";
const LC2C_CAT_OUT: &[u8] = b"/tmp/lc2c_cat.out\0";
const LC2C_BASH_STDOUT: &[u8] = b"/tmp/lc2c_bash.out\0";
const LC2C_PY_OUT: &[u8] = b"/tmp/lc2c_py.out\0";
const LC2C_INPUT_DATA: &[u8] = b"alpha\nbeta\ngamma\n";
const LC2C_ARG_ONE: &[u8] = b"-1\0";
const LC2C_ARG_DASH_C: &[u8] = b"-c\0";
const LC2C_BASH_SCRIPT: &[u8] = b"x=lc2c; n=$((20+22)); echo \"$x-$n\" > /tmp/lc2c/bash.out\0";
const LC2C_PY_CODE: &[u8] = b"import json, math, os; print(\"LC2C-PY\", math.gcd(84, 36), json.dumps({\"k\": sum(range(5))}, sort_keys=True), int(os.getpid() > 0))\0";
const LC2C_PY_ENV_HOME: &[u8] = b"PYTHONHOME=/usr\0";
const LC2C_PY_ENV_NO_PYC: &[u8] = b"PYTHONDONTWRITEBYTECODE=1\0";
const LC2C_PY_ENV_PATH: &[u8] = b"PATH=/usr/bin:/bin\0";

/// LC-2-c: 跑一个真实 glibc 程序并可选重定向 stdout；`envp` 为空切片即空环境.
fn lc2c_run(path: &[u8], argv: &[*const u8], out_path: Option<&[u8]>, envp: &[*const u8]) -> i32 {
    let child = fork();
    if child == 0 {
        if let Some(out) = out_path {
            let fd = fs_open(out, O_WRONLY | O_CREAT | O_TRUNC, 0o644);
            if fd < 0 {
                proc_exit(90);
            }
            if dup2_fd(fd, 1) != 1 {
                proc_exit(91);
            }
            if fd > 2 {
                let _ = fs_close(fd);
            }
        }
        let _ = proc_exec(path, argv, envp);
        proc_exit(92);
    }
    let Ok(pid) = i32::try_from(child) else {
        return -1;
    };
    let mut status = 0i32;
    let reaped = wait_pid_status(pid, &mut status);
    if reaped == i64::from(pid) { status } else { -1 }
}

/// LC-2-c: 经显式 loader 调用主 ELF 超过 1 MiB 可加载前缀预算的发行版程序.
///
/// `/opt/edgine-test/bin/bash`（约 1.3 MiB）与 `/usr/bin/python3.13`（约 6.6 MiB）直接 exec 会
/// 被 ELF 可加载前缀预算拒绝；以 loader 为主程序、目标程序为其 `argv[1]` 是
/// Linux `ld.so` 的既有调用形态，loader 用 `mmap` 映射各 `PT_LOAD`，不触发内核
/// 前缀读取上限.
fn lc2c_loader_run(
    program: &[u8],
    payload: &[u8],
    out_path: Option<&[u8]>,
    envp: &[*const u8],
) -> i32 {
    let launch: [*const u8; 5] = [
        GLIBC_LOADER_EXEC_PATH.as_ptr().cast::<u8>(),
        program.as_ptr().cast::<u8>(),
        LC2C_ARG_DASH_C.as_ptr().cast::<u8>(),
        payload.as_ptr().cast::<u8>(),
        core::ptr::null(),
    ];
    lc2c_run(GLIBC_LOADER_EXEC_PATH, &launch, out_path, envp)
}

fn lc2c_report(name: &str, rc: i32, ok: bool, out_path: Option<&[u8]>) {
    line(|w| {
        w.s("[COMPAT] LC2C ").s(name);
        if ok {
            w.s(" PASS");
            return;
        }
        w.s(" FAIL rc=").d(i64::from(rc));
        if let Some(path) = out_path {
            let mut buf = [0u8; 160];
            if let Some(len) = lc1c_read(path, &mut buf) {
                w.s(" out=");
                for &byte in &buf[..len] {
                    w.c(byte);
                }
            }
        }
    });
}

fn lc2c_setup() -> bool {
    let _ = fs_mkdir(b"/tmp\0");
    let _ = fs_mkdir(LC2C_DIR);
    for path in [
        LC2C_LS_OUT,
        LC2C_CAT_OUT,
        LC2C_BASH_OUT,
        LC2C_BASH_STDOUT,
        LC2C_PY_OUT,
        LC2C_COPY,
        LC2C_MOVED,
    ] {
        let _ = fs_unlink(path);
    }
    lc1c_write(LC2C_INPUT, LC2C_INPUT_DATA)
}

/// LC-2-c: 真实程序组合端到端探针.
///
/// 验收口径：每个程序能启动、完成一个真实任务（输出/文件效果可验证）、
/// 正常退出（exit 0）；coreutils 五件走直接 `exec`（内核 `PT_INTERP` 路径），
/// bash/python3 走显式 loader（loader `mmap` 路径）。逐项打印
/// `[COMPAT] LC2C <APP> PASS|FAIL`，最后打印汇总行.
fn lc2c_real_probe() {
    if !file_present(LC2C_LS) {
        println("[COMPAT] LC2C SKIP: no carrier");
        return;
    }
    if !lc2c_setup() {
        println("[COMPAT] LC2C FAIL: setup");
        return;
    }

    let ls_argv = [
        LC2C_LS.as_ptr().cast::<u8>(),
        LC2C_ARG_ONE.as_ptr().cast::<u8>(),
        LC2C_DIR.as_ptr().cast::<u8>(),
        core::ptr::null(),
    ];
    let s_ls = lc2c_run(LC2C_LS, &ls_argv, Some(LC2C_LS_OUT), &[]);
    let ls_ok = s_ls == 0 && lc1c_file_contains(LC2C_LS_OUT, b"input.txt");
    lc2c_report("LS", s_ls, ls_ok, Some(LC2C_LS_OUT));

    let cat_argv = [
        LC2C_CAT.as_ptr().cast::<u8>(),
        LC2C_INPUT.as_ptr().cast::<u8>(),
        core::ptr::null(),
    ];
    let s_cat = lc2c_run(LC2C_CAT, &cat_argv, Some(LC2C_CAT_OUT), &[]);
    let cat_ok = s_cat == 0 && lc1c_file_equals(LC2C_CAT_OUT, LC2C_INPUT_DATA);
    lc2c_report("CAT", s_cat, cat_ok, Some(LC2C_CAT_OUT));

    let cp_argv = [
        LC2C_CP.as_ptr().cast::<u8>(),
        LC2C_INPUT.as_ptr().cast::<u8>(),
        LC2C_COPY.as_ptr().cast::<u8>(),
        core::ptr::null(),
    ];
    let s_cp = lc2c_run(LC2C_CP, &cp_argv, None, &[]);
    let cp_ok = s_cp == 0
        && lc1c_file_equals(LC2C_COPY, LC2C_INPUT_DATA)
        && lc1c_file_equals(LC2C_INPUT, LC2C_INPUT_DATA);
    lc2c_report("CP", s_cp, cp_ok, None);

    let mv_argv = [
        LC2C_MV.as_ptr().cast::<u8>(),
        LC2C_COPY.as_ptr().cast::<u8>(),
        LC2C_MOVED.as_ptr().cast::<u8>(),
        core::ptr::null(),
    ];
    let s_mv = lc2c_run(LC2C_MV, &mv_argv, None, &[]);
    let mv_ok =
        s_mv == 0 && lc1c_file_equals(LC2C_MOVED, LC2C_INPUT_DATA) && !file_present(LC2C_COPY);
    lc2c_report("MV", s_mv, mv_ok, None);

    let rm_argv = [
        LC2C_RM.as_ptr().cast::<u8>(),
        LC2C_MOVED.as_ptr().cast::<u8>(),
        core::ptr::null(),
    ];
    let s_rm = lc2c_run(LC2C_RM, &rm_argv, None, &[]);
    let rm_ok = s_rm == 0 && !file_present(LC2C_MOVED);
    lc2c_report("RM", s_rm, rm_ok, None);

    let s_bash = lc2c_loader_run(LC2C_BASH, LC2C_BASH_SCRIPT, None, &[]);
    let bash_ok = s_bash == 0 && lc1c_file_equals(LC2C_BASH_OUT, b"lc2c-42\n");
    lc2c_report("BASH", s_bash, bash_ok, Some(LC2C_BASH_OUT));

    let py_env: [*const u8; 4] = [
        LC2C_PY_ENV_HOME.as_ptr().cast::<u8>(),
        LC2C_PY_ENV_NO_PYC.as_ptr().cast::<u8>(),
        LC2C_PY_ENV_PATH.as_ptr().cast::<u8>(),
        core::ptr::null(),
    ];
    let s_py = lc2c_loader_run(LC2C_PYTHON, LC2C_PY_CODE, Some(LC2C_PY_OUT), &py_env);
    let py_ok = s_py == 0 && lc1c_file_equals(LC2C_PY_OUT, b"LC2C-PY 12 {\"k\": 10} 1\n");
    lc2c_report("PY", s_py, py_ok, Some(LC2C_PY_OUT));

    let all_ok = ls_ok && cat_ok && cp_ok && mv_ok && rm_ok && bash_ok && py_ok;
    if all_ok {
        println("[COMPAT] LC2C PASS: coreutils bash python3");
    } else {
        println("[COMPAT] LC2C FAIL");
    }
}

/// LC-2-a: 静态 glibc 探针。载体无解释器、无动态段，子进程自行验证
/// TLS、`brk`、stdio 与 `getrandom` 并打印 `[STATIC] ...` / `[COMPAT]` 标记；
/// 父进程仅按 `wait_pid_status` 与退出码判定，成功打印 `[GLIBC] STATIC PASS`。
fn glibc_static_probe() {
    if !file_present(GLIBC_STATIC_PATH) {
        println("[GLIBC] STATIC SKIP: no carrier");
        return;
    }
    let child = fork();
    if child == 0 {
        let argv: [*const u8; 2] = [GLIBC_STATIC_PATH.as_ptr().cast::<u8>(), core::ptr::null()];
        let rc = proc_exec(GLIBC_STATIC_PATH, &argv, &[]);
        print("[GLIBC] STATIC child exec rc=");
        print_dec(rc);
        print_char(b'\n');
        proc_exit(3);
    }
    let Ok(pid) = i32::try_from(child) else {
        println("[GLIBC] STATIC FAIL: fork");
        return;
    };
    let mut status = 0i32;
    let reaped = wait_pid_status(pid, &mut status);
    if reaped == i64::from(pid) && status == 0 {
        println("[GLIBC] STATIC PASS");
    } else {
        print("[GLIBC] STATIC FAIL: status=");
        print_dec(i64::from(status));
        print(" reap=");
        print_dec(reaped);
        print_char(b'\n');
    }
}

/// 子进程侧: 按腿切换视图 → `execve(exectest, argv, envp)`; exec 失败不返回.
fn exec_leg_child(leg: &'static [u8]) -> ! {
    let view_rc = if leg == EXEC_LEG_CWD {
        env_chdir(b"/opt/edgine-test/bin\0")
    } else {
        env_chroot(b"/opt/edgine-test/bin\0")
    };
    if view_rc != 0 {
        // 失败必须把腿名与返回码带出来: 父进程只看到 wstatus, 静默退出码无法
        // 区分"路径不存在 / 缺 CAP_SYS_ADMIN / 参数非法".
        print("[EXEC] FAIL: view ");
        print(core::str::from_utf8(leg).unwrap_or("?"));
        print(" rc=");
        print_dec(i64::from(view_rc));
        print_char(b'\n');
        proc_exit(2);
    }
    // cwd 腿用相对名 (由 cwd 解析), root 腿用视图绝对路径 (由 root 前缀解析).
    let (leg_cstr, path): (&core::ffi::CStr, &[u8]) = if leg == EXEC_LEG_CWD {
        (c"cwd", b"exectest\0")
    } else {
        (c"root", b"/exectest\0")
    };
    let argv: [*const u8; 4] = [
        c"exectest".as_ptr().cast::<u8>(),
        leg_cstr.as_ptr().cast::<u8>(),
        c"K07B".as_ptr().cast::<u8>(),
        core::ptr::null(),
    ];
    let envp: [*const u8; 3] = [
        c"K07B_ENV=1".as_ptr().cast::<u8>(),
        c"K07B_BATCH=2".as_ptr().cast::<u8>(),
        core::ptr::null(),
    ];
    let exec_rc = proc_exec(path, &argv, &envp);
    // exec 成功不返回; 返回即失败, 带上 errno 便于区分 ENOENT / EACCES.
    print("[EXEC] FAIL: exec ");
    print(core::str::from_utf8(leg).unwrap_or("?"));
    print(" rc=");
    print_dec(exec_rc);
    print_char(b'\n');
    proc_exit(3);
}

// ============================================================
// #108 丙: aarch64 缺页 / COW 恢复路径真链探针
// ============================================================
//
// 只在 aarch64 编译: 本探针验的正是这条链 —— EL0 的写保护/未映射故障经
// `sync_exception_handler` → `handle_user_page_fault` 改正页表与帧持有计数 →
// `eret` 重试**同一条**指令. x86_64 侧同语义由 `idt::handlers` 那条链与既有
// QEMU 断言覆盖, 不在此重复.
//
// 三腿各打一条互不重叠的分支, 任一腿红即可定位缺口:
// - `copy` : fork 把父子两侧 leaf 同时置只读且帧持有计数 = 2 ⇒ 子侧首次写入走
//            **分配 + 复制 + 旧帧递减**那条分支. 子侧写后回读必须读到新值 (证明
//            重试执行的就是那条写指令 —— 返回时若跳过一条指令, 回读仍是旧值);
//            父侧回读必须保持旧值 (证明真分了新帧, 而非父子继续共用).
// - `reuse`: 子进程被收割后其页表已拆除 ⇒ 计数回到 1, 父侧再写走**就地恢复可写**
//            那条分支 (§8.1: 计数 <= 1 不复制). 与 `copy` 互补, 两分支各自钉住.
// - `stack`: 递归下降到装载期预映射的 64KB 栈之外 ⇒ **未映射页的翻译故障** ⇒
//            匿名按需分页 / 栈增长分支. 这条腿与权限故障那条覆盖 `is_demand_pageable`
//            的两个类 (Translation 与 Permission), 缺一类即另一类无从验证.
//
// 失败处置口径: 缺页未恢复时故障进程被内核终止 (EL0 同步异常 → terminate, 退出码
// = pid), 故每腿的风险动作都放进**子进程**, "被杀"落在子进程而非 init, 父进程只看
// 退出码 —— 启动日志因此仍能把后续探针跑完, 红机不掩盖其它判据.

/// 探针靶格的三个取值: 父预写 / 子写 / 子收割后父再写.
#[cfg(target_arch = "aarch64")]
const COW_MAGIC_PARENT: u64 = 0xC0C0_A800_0000_0001;
#[cfg(target_arch = "aarch64")]
const COW_MAGIC_CHILD: u64 = 0xC0C0_A800_0000_0002;
#[cfg(target_arch = "aarch64")]
const COW_MAGIC_LATE: u64 = 0xC0C0_A800_0000_0003;
// ============================================================
// MM-01 匿名共享映射 e2e (x86_64)
// ============================================================

/// MM-01 探针页大小 (用户 ABI 固定 4 KiB).
#[cfg(target_arch = "x86_64")]
const ANON_SHARED_PAGE: u64 = 4096;
/// 共享映射长度 = 两页: 第一页 fork 前写, 第二页 fork 后由子进程首次触页,
/// 分别覆盖“已存在共享页”和“fork 后新建共享页”两条路径.
#[cfg(target_arch = "x86_64")]
const ANON_SHARED_LEN: u64 = ANON_SHARED_PAGE * 2;
/// 父进程写入共享页的初值.
#[cfg(target_arch = "x86_64")]
const ANON_SHARED_PARENT: u64 = 0x414E_4F4E_0000_0001;
/// 子进程写入共享页的值; 父进程回读必须等于它.
#[cfg(target_arch = "x86_64")]
const ANON_SHARED_CHILD: u64 = 0x414E_4F4E_0000_0002;
/// 子进程在 fork 后首次触页写入的值.
#[cfg(target_arch = "x86_64")]
const ANON_SHARED_LATE: u64 = 0x414E_4F4E_0000_0003;
/// 私有映射负测试的父子值.
#[cfg(target_arch = "x86_64")]
const ANON_PRIVATE_PARENT: u64 = 0x5052_4956_0000_0001;
#[cfg(target_arch = "x86_64")]
const ANON_PRIVATE_CHILD: u64 = 0x5052_4956_0000_0002;

/// 读 `sysinfo(2)` 的 `freeram` 并换算为 kB.
///
/// `freeram` 由内核 `pmm_get_free_pages()` 按页换算, 不再需要测试专用挂载
/// `/proc`; 同时把 `sysinfo` 的硬编码内存读数改为真实 PMM 读数.
#[cfg(target_arch = "x86_64")]
fn read_memfree_kb() -> Option<u64> {
    let mut info = SysInfo::default();
    if sysinfo(&mut info) != 0 {
        return None;
    }
    Some(info.freeram / 1024)
}

/// 映射一页未触页的私有匿名 guard; 只占 VMA, 用于触发 `munmap` 的
/// `release_tail` 排空延迟释放链.
#[cfg(target_arch = "x86_64")]
fn anon_probe_guard(label: &str) -> Option<u64> {
    let guard = mmap(
        0,
        ANON_SHARED_PAGE,
        PROT_READ | PROT_WRITE,
        MAP_PRIVATE | MAP_ANONYMOUS,
        -1,
        0,
    );
    if guard <= 0 {
        print("[ANONSHARED] FAIL: mmap ");
        print(label);
        print(" rc=");
        print_dec(guard);
        print_char(b'\n');
        return None;
    }
    let Ok(addr) = u64::try_from(guard) else {
        print("[ANONSHARED] FAIL: ");
        print(label);
        print(" addr overflow\n");
        return None;
    };
    Some(addr)
}

/// 共享映射的双进程读写腿: 父写 → 子读/写 → 父读, 覆盖 fork 前已触页与
/// fork 后子进程首次触页两页.
#[cfg(target_arch = "x86_64")]
fn anon_shared_fork_ok(shared_addr: u64) -> bool {
    // SAFETY: `shared_addr` 来自两页可读写 `mmap`, 8 字节 u64 写入在页内且对齐;
    // volatile 防止编译器把父子写读折叠成常量, 折叠后判据不再证明真实缺页/共享.
    unsafe { core::ptr::write_volatile(shared_addr as *mut u64, ANON_SHARED_PARENT) };

    let child = fork();
    if child == 0 {
        // SAFETY: fork 后子进程持同一 VA 布局, `shared_addr` 在子侧仍有效可读写.
        let seen = unsafe { core::ptr::read_volatile(shared_addr as *const u64) };
        // SAFETY: 同上; 这条写必须落在父进程同一物理页上, 父侧回读才可见.
        unsafe { core::ptr::write_volatile(shared_addr as *mut u64, ANON_SHARED_CHILD) };
        // SAFETY: 同上.
        let after = unsafe { core::ptr::read_volatile(shared_addr as *const u64) };
        // 第二页 fork 前未触页: 子进程首次写由缺页创建共享对象页, 父进程随后
        // 读同一 VA 必须看到该值. 这条腿覆盖“fork 后新建共享页”而非仅复制已有 PTE.
        let late_addr = shared_addr + ANON_SHARED_PAGE;
        // SAFETY: 第二页仍在 mmap 的两页映射内, 页对齐且可读写.
        unsafe { core::ptr::write_volatile(late_addr as *mut u64, ANON_SHARED_LATE) };
        // SAFETY: 同上.
        let late = unsafe { core::ptr::read_volatile(late_addr as *const u64) };
        exit_group(
            if seen == ANON_SHARED_PARENT && after == ANON_SHARED_CHILD && late == ANON_SHARED_LATE
            {
                0
            } else {
                11
            },
        );
    }
    let Ok(shared_pid) = i32::try_from(child) else {
        print("[ANONSHARED] FAIL: fork rc=");
        print_dec(child.cast_signed());
        print_char(b'\n');
        return false;
    };
    let mut status = 0i32;
    let reaped = wait_pid_status(shared_pid, &mut status);
    // SAFETY: 子进程已收割, `shared_addr` 仍是本进程有效映射; volatile 读见上.
    let parent_sees = unsafe { core::ptr::read_volatile(shared_addr as *const u64) };
    // SAFETY: 第二页仍在 mmap 映射内; 父进程首次读该页, 应命中子进程创建的共享页.
    let parent_late =
        unsafe { core::ptr::read_volatile((shared_addr + ANON_SHARED_PAGE) as *const u64) };
    reaped == i64::from(shared_pid)
        && status == 0
        && parent_sees == ANON_SHARED_CHILD
        && parent_late == ANON_SHARED_LATE
}

/// 真实双进程验证匿名 `MAP_SHARED`：
/// 父写 → fork → 子读可见 → 子写 → 父读可见；`MAP_PRIVATE` 同形负测试锁 COW 隔离；
/// 最后验证匿名共享 `msync` 返回 0 且不破坏数据.
#[cfg(target_arch = "x86_64")]
fn anon_shared_probe() {
    // 两块未触页的私有映射只占 VMA、不占物理帧, 也不分配页表: 一块在私有负
    // 测试后用来排空它留下的延迟释放帧, 另一块在共享映射解除后触发排空.
    let Some(flush_guard_addr) = anon_probe_guard("flush guard") else {
        return;
    };
    let Some(drain_guard_addr) = anon_probe_guard("drain guard") else {
        return;
    };
    let shared = mmap(
        0,
        ANON_SHARED_LEN,
        PROT_READ | PROT_WRITE,
        MAP_SHARED | MAP_ANONYMOUS,
        -1,
        0,
    );
    if shared <= 0 {
        print("[ANONSHARED] FAIL: mmap shared rc=");
        print_dec(shared);
        print_char(b'\n');
        return;
    }
    let Ok(shared_addr) = u64::try_from(shared) else {
        print("[ANONSHARED] FAIL: mmap shared addr overflow\n");
        return;
    };
    let shared_ok = anon_shared_fork_ok(shared_addr);

    let private_ok = anon_private_isolation();
    // 私有负测试自行 munmap 后仍有帧在延迟释放链上; 先等 TLB 代追平并解除
    // flush guard 触发 release_tail, 把这段残留排空后再取基线, 否则之后的
    // 增量会混入私有腿的帧, 无法证明共享两页确实归还.
    let flush_nap = Timespec {
        tv_sec: 0,
        tv_nsec: 20_000_000,
    };
    let _ = nanosleep(&flush_nap);
    if munmap(flush_guard_addr, ANON_SHARED_PAGE) != 0 {
        print("[ANONSHARED] FAIL: flush guard munmap\n");
        return;
    }
    // 共享映射仍持有两页, 且此刻的 MemFree 不再含私有腿的待释放帧; 解除共享
    // 映射后的增量只可能来自共享对象帧与它自身的页表 leaf.
    let Some(memfree_mapped) = read_memfree_kb() else {
        print("[ANONSHARED] FAIL: sysinfo mapped\n");
        return;
    };

    let msync_ok = msync(shared_addr, ANON_SHARED_LEN, MS_SYNC) == 0;
    // SAFETY: `shared_addr` 仍是有效共享映射; msync 是 no-op, 数据必须保持子进程写入值.
    let msync_data_ok = unsafe { core::ptr::read_volatile(shared_addr as *const u64) }
        == ANON_SHARED_CHILD
        // SAFETY: 第二页同样仍在映射内; no-op 不得清掉子进程创建页的内容.
        && unsafe { core::ptr::read_volatile((shared_addr + ANON_SHARED_PAGE) as *const u64) }
            == ANON_SHARED_LATE;
    let msync_ok = msync_ok && msync_data_ok;

    let unmap_ok = munmap(shared_addr, ANON_SHARED_LEN) == 0 && private_ok;

    // 给 remote TLB 代追平留一个调度窗口, 再解除未触页 guard: `munmap` 出口的
    // release_tail 会机会式排空 pending 链, 把共享页帧真正归还 PMM.
    let drain_nap = Timespec {
        tv_sec: 0,
        tv_nsec: 20_000_000,
    };
    let _ = nanosleep(&drain_nap);
    let drain_ok = munmap(drain_guard_addr, ANON_SHARED_PAGE) == 0;

    // 退出帧计数: 以“映射仍在”为基线, munmap 必须把两页共享帧还回 PMM. 不拿
    // 开机基线比全量, 因为 fork 任务结构/内核堆缓存不会全部退回 PMM; 这里只判
    // 共享映射自身是否归还至少 `ANON_SHARED_LEN` 的帧量 (2 × 4KiB).
    let memfree_after = read_memfree_kb();
    let frames_ok = memfree_after
        .is_some_and(|after| after >= memfree_mapped.saturating_add(ANON_SHARED_LEN / 1024));
    let after_kb = memfree_after
        .and_then(|kb| i64::try_from(kb).ok())
        .unwrap_or(-1);
    let mapped_kb = i64::try_from(memfree_mapped).unwrap_or(-1);

    if shared_ok && private_ok && msync_ok && unmap_ok && drain_ok && frames_ok {
        print("[ANONSHARED] PASS: fork-shared-write+private-isolated+msync-noop+frames ");
        print_dec(mapped_kb);
        print_char(b'/');
        print_dec(after_kb);
        print_char(b'\n');
    } else {
        print("[ANONSHARED] FAIL: shared=");
        print_dec(i64::from(shared_ok));
        print(" private=");
        print_dec(i64::from(private_ok));
        print(" msync=");
        print_dec(i64::from(msync_ok));
        print(" unmap=");
        print_dec(i64::from(unmap_ok));
        print(" drain=");
        print_dec(i64::from(drain_ok));
        print(" frames=");
        print_dec(i64::from(frames_ok));
        print(" memfree=");
        print_dec(mapped_kb);
        print_char(b'/');
        print_dec(after_kb);
        print_char(b'\n');
    }
}

/// `MAP_PRIVATE|MAP_ANONYMOUS` 负测试: fork 后子进程写入不得改变父进程页;
/// 返回是否 COW 隔离成立且私有映射已成功解除.
#[cfg(target_arch = "x86_64")]
fn anon_private_isolation() -> bool {
    let private = mmap(
        0,
        ANON_SHARED_PAGE,
        PROT_READ | PROT_WRITE,
        MAP_PRIVATE | MAP_ANONYMOUS,
        -1,
        0,
    );
    if private <= 0 {
        print("[ANONSHARED] FAIL: mmap private rc=");
        print_dec(private);
        print_char(b'\n');
        return false;
    }
    let Ok(private_addr) = u64::try_from(private) else {
        print("[ANONSHARED] FAIL: mmap private addr overflow\n");
        return false;
    };
    // SAFETY: `private_addr` 是刚返回的可读写页, 写 8 字节 u64 在页内且对齐.
    unsafe { core::ptr::write_volatile(private_addr as *mut u64, ANON_PRIVATE_PARENT) };

    let child = fork();
    if child == 0 {
        // SAFETY: fork 后子侧同一 VA 布局; 这条写触发 COW, 不得改父进程页.
        unsafe { core::ptr::write_volatile(private_addr as *mut u64, ANON_PRIVATE_CHILD) };
        // SAFETY: 同上; 子侧必须读到自己刚写的值.
        let after = unsafe { core::ptr::read_volatile(private_addr as *const u64) };
        exit_group(if after == ANON_PRIVATE_CHILD { 0 } else { 12 });
    }
    let Ok(private_pid) = i32::try_from(child) else {
        print("[ANONSHARED] FAIL: fork2 pid overflow\n");
        return false;
    };
    let mut status = 0i32;
    let reaped = wait_pid_status(private_pid, &mut status);
    // SAFETY: 子进程已收割, `private_addr` 仍是本进程有效映射; volatile 读见上.
    let intact = unsafe { core::ptr::read_volatile(private_addr as *const u64) };
    let isolated = reaped == i64::from(private_pid) && status == 0 && intact == ANON_PRIVATE_PARENT;
    let unmapped = munmap(private_addr, ANON_SHARED_PAGE) == 0;
    isolated && unmapped
}

/// 深栈腿每帧字节数与下降层数: 二者之积必须严格大于装载期预映射的用户栈
/// (`config::memory::USER_STACK_SIZE` = 64KB) 才碰得到未映射页. 取 400 × 512
/// = 200KB. 单帧小于页, 故不引入编译器栈探针 (probestack) 依赖.
#[cfg(target_arch = "aarch64")]
const COW_DESCEND_FRAME_BYTES: usize = 512;
#[cfg(target_arch = "aarch64")]
const COW_DESCEND_STEPS: u32 = 400;
/// 深栈腿写入的标记字节 (任意非零值, 只判写后读回一致).
#[cfg(target_arch = "aarch64")]
const COW_STACK_MARK: u8 = 0x5A;
/// 语义不符时子进程的退出码. 与"被内核终止"的退出码 (pid) 同为非零 ⇒ 判定都是
/// 红, 此处只区分诊断粒度, 不参与通过/失败判据.
#[cfg(target_arch = "aarch64")]
const COW_EXIT_MISMATCH: i32 = 11;
#[cfg(target_arch = "aarch64")]
const COW_EXIT_STACK: i32 = 12;

/// aarch64 缺页/COW 恢复路径探针入口: 三腿全过才打 PASS.
#[cfg(target_arch = "aarch64")]
fn cow_probe() {
    let (copy_ok, reuse_ok) = cow_fault_legs();
    let stack_ok = cow_stack_leg();
    if copy_ok && reuse_ok && stack_ok {
        println("[COW] PASS: cow-copy+cow-reuse+stack-grow");
    } else {
        print("[COW] FAIL: copy=");
        print_dec(i64::from(copy_ok));
        print(" reuse=");
        print_dec(i64::from(reuse_ok));
        print(" stack=");
        print_dec(i64::from(stack_ok));
        print_char(b'\n');
    }
}

/// `copy` + `reuse` 两腿共用一个靶格: 它位于**已映射的可写用户栈页**内, 故 fork
/// 时必然被置只读并与子进程共享 (帧持有计数 2), 两侧的首次写入都只能靠缺页恢复.
///
/// 返回 `(copy_ok, reuse_ok)`.
#[cfg(target_arch = "aarch64")]
fn cow_fault_legs() -> (bool, bool) {
    // 预写: 让该页在 fork 前确定已映射且可写 (不依赖首触语义).
    let mut cell = COW_MAGIC_PARENT;
    let cell_ptr = core::ptr::from_mut(&mut cell);

    let child = fork();
    if child == 0 {
        cow_child_body(cell_ptr);
    }
    let Ok(pid) = i32::try_from(child) else {
        return (false, false);
    };

    // `copy` 腿: 子进程按 wstatus == 0 才算"写生效 + 重试到同一条指令".
    let mut status = 0i32;
    let child_reaped = wait_pid_status(pid, &mut status);
    let child_ok = child_reaped == i64::from(pid) && status == 0;
    // 父侧回读必须仍是预写值: 子侧写入若落在共用帧上 (只读位没置上 / 极性写反),
    // 这里就会读到 COW_MAGIC_CHILD.
    // SAFETY: cell_ptr 指向本帧内的 u64, 父子各自持副本; volatile 读写防止编译器
    // 把"写后读"折叠成常量 —— 折叠后本判据就不再证明那条写指令真的落了页.
    let parent_intact = unsafe { core::ptr::read_volatile(cell_ptr) } == COW_MAGIC_PARENT;
    let copy_ok = child_ok && parent_intact;

    // `reuse` 腿: 子进程页表已随收割拆除 ⇒ 本 leaf 的持有计数回到 1, 父侧再写
    // 走"就地恢复可写"分支 (不复制).
    // SAFETY: 同上, cell_ptr 指向本帧内有效 u64.
    unsafe { core::ptr::write_volatile(cell_ptr, COW_MAGIC_LATE) };
    // SAFETY: 同上一处 —— cell_ptr 仍指向本帧内的 cell (函数未返回), 本次读的就是刚
    // 写入的同一地址; 子进程已收割, 该 leaf 持有计数回到 1, 除本线程外无第二个持有者.
    // volatile 防"写后读"被折叠成常量, 否则本判据不再证明就地恢复可写真的生效.
    let reuse_ok = unsafe { core::ptr::read_volatile(cell_ptr) } == COW_MAGIC_LATE;

    (copy_ok, reuse_ok)
}

/// 子进程侧: 读回父预写值 → 写入自己的值 → 立即回读 → 按结果定退出码.
///
/// 回读不等价 ⇒ 恢复后没重试到那条写指令 (或复制来的是错页); 首读不等价 ⇒ fork
/// 没把内容交接到子侧. 两种都记 `[COW] FAIL` 并以非零码退出, 由父侧的收割判据兜住.
#[cfg(target_arch = "aarch64")]
fn cow_child_body(cell_ptr: *mut u64) -> ! {
    // SAFETY: 本进程与父进程共用同一 VA 布局 (fork 语义), cell_ptr 是本帧内 u64
    // 的地址; 用 volatile 读写见 `cow_fault_legs` 的同一理由 (防值折叠).
    let seen = unsafe { core::ptr::read_volatile(cell_ptr) };
    // SAFETY: 同上 —— fork 后子进程持同一 VA 布局, cell_ptr 在子侧仍指向有效且 8 字节
    // 对齐的 u64 (源自父侧 `&mut cell`), 落在本进程已映射的栈页内. 该页此刻是与父共享
    // 的只读帧, 本条写故意触发写保护缺页, 由内核 COW 恢复成子侧私有帧后重试同一条指令
    // (被测链路见 `cow_fault_legs` 文档). volatile 保证这条写不被折叠掉, 否则缺页不发生.
    unsafe { core::ptr::write_volatile(cell_ptr, COW_MAGIC_CHILD) };
    // SAFETY: 同上.
    let after = unsafe { core::ptr::read_volatile(cell_ptr) };
    let seen_ok = seen == COW_MAGIC_PARENT;
    let after_ok = after == COW_MAGIC_CHILD;
    if !(seen_ok && after_ok) {
        print("[COW] FAIL: child seen_ok=");
        print_dec(i64::from(seen_ok));
        print(" after_ok=");
        print_dec(i64::from(after_ok));
        print_char(b'\n');
        proc_exit(COW_EXIT_MISMATCH);
    }
    // 成功路径不打印: 本进程退出后父进程才汇总, 避免交叉行.
    proc_exit(0);
}

/// `stack` 腿: 深栈风险动作放进子进程 —— 未恢复的翻译故障会终止本进程.
#[cfg(target_arch = "aarch64")]
fn cow_stack_leg() -> bool {
    let child = fork();
    if child == 0 {
        if !descend_touch(COW_DESCEND_STEPS) {
            print("[COW] FAIL: stack not retained");
            print_char(b'\n');
            proc_exit(COW_EXIT_STACK);
        }
        proc_exit(0);
    }
    let Ok(pid) = i32::try_from(child) else {
        return false;
    };
    let mut status = 0i32;
    wait_pid_status(pid, &mut status) == i64::from(pid) && status == 0
}

/// 递归下降 `depth` 层 (每帧 [`COW_DESCEND_FRAME_BYTES`] 字节), 每层写并回读
/// 本帧末字节.
///
/// 前 [`COW_DESCEND_FRAME_BYTES`] × 若干层落在预映射栈内 (无故障), 越过 64KB 后
/// 每次触及新页都是**未映射页的写**: 恢复路径必须建页并重试那条写指令, 否则本层
/// 回读不等价. 回溯时再读一次, 判"扩展出的映射在深层返回前没有失效".
///
/// `#[inline(never)]` 是判据的一部分: 内联会把帧合流, 下降量不再由层数决定.
#[cfg(target_arch = "aarch64")]
#[inline(never)]
fn descend_touch(depth: u32) -> bool {
    let mut pad = [core::mem::MaybeUninit::<u8>::uninit(); COW_DESCEND_FRAME_BYTES];
    let byte_ptr = core::ptr::from_mut(&mut pad[COW_DESCEND_FRAME_BYTES - 1]).cast::<u8>();
    // SAFETY: pad 是本帧内的栈数组, byte_ptr 指向其界内元素; 该字节由本函数先写
    // 后读, 不存在读取未初始化内容的路径. volatile 保证写真的落页 (否则编译器可
    // 把读折叠成常量), 也保证该页确实被访问 —— 未映射时这正是缺页的来源.
    unsafe { byte_ptr.write_volatile(COW_STACK_MARK) };
    // SAFETY: 同上 —— byte_ptr 指向本帧 pad 的界内末元素 (u8, 对齐 1), 上一条
    // write_volatile 已把该字节初始化, 故本次读不读未初始化内容; pad 随本帧存活,
    // 递归下降尚未返回. volatile 防"写后读"折叠成常量, 否则本层判据失效.
    let first_ok = unsafe { byte_ptr.read_volatile() } == COW_STACK_MARK;
    let deep_ok = depth == 0 || descend_touch(depth - 1);
    // SAFETY: 同上, byte_ptr 仍指向本帧 (未返回) 内元素.
    let retain_ok = unsafe { byte_ptr.read_volatile() } == COW_STACK_MARK;
    first_ok && deep_ok && retain_ok
}

/// 用户态 IPv6 UDP 收发探针 (P6a SLAAC 联调).
///
/// 端到端验证用户态 IPv6 socket 路径:
/// 1. `socket(AF_INET6, SOCK_DGRAM, IPPROTO_UDP)` 创建双栈 UDP socket;
/// 2. `bind` 到 `[::]:7777` (Linux 布局 `SockaddrIn6`, family 主机序 / 端口网络序);
/// 3. 向宿主回显服务 `fd00::1:9999` `sendto` 载荷, 有界重试至 SLAAC 全局地址就绪;
/// 4. `recv` 回显并校验内容一致.
///
/// 宿主侧回显服务由 `scripts/qemu_slaac_test.sh` 启动; 未就绪时 (如默认
/// slirp 无 RA) 有界重试后打印 FAIL 并继续, 不阻塞启动.
#[cfg(target_arch = "x86_64")]
fn ipv6_udp_probe() {
    // 本地绑定端口 / 宿主回显端口, 与 qemu_slaac_test.sh 约定一致.
    const LOCAL_PORT: u16 = 7777;
    const ECHO_PORT: u16 = 9999;
    // sockaddr_in6 定长布局: 2+2+4+16+4 = 28 字节.
    const SOCKADDR_IN6_LEN: u32 = 28;
    // 最大重试轮数 (每轮 50ms); SLAAC 地址由 RA 异步派生, 需留出等待窗口.
    const MAX_TRIES: u32 = 60;

    let fd = socket(AF_INET6, SOCK_DGRAM, IPPROTO_UDP);
    if fd < 0 {
        print("[net6] FAIL: socket()=");
        print_dec(i64::from(fd));
        print_char(b'\n');
        return;
    }
    // 有界重试轮询依赖 recv 立即返回 -EAGAIN: 显式置非阻塞. P5b 起 socket 默认
    // 阻塞, 无应答者时 recv 会永久挂起, 探针必须 O_NONBLOCK 才能收敛到 FAIL 后继续.
    let _ = fcntl(fd, F_SETFL, O_NONBLOCK as u64);

    // 本地 [::]:7777 — sin6_family 主机序 (NE), sin6_port 网络序 (BE).
    let local = SockaddrIn6 {
        sin6_family: u16::try_from(AF_INET6).expect("AF_INET6 超出 u16"),
        sin6_port: LOCAL_PORT.to_be(),
        sin6_flowinfo: 0,
        sin6_addr: In6Addr { s6_addr: [0u8; 16] },
        sin6_scope_id: 0,
    };
    let rc = bind(fd, (&raw const local).cast::<u8>(), SOCKADDR_IN6_LEN);
    if rc < 0 {
        print("[net6] FAIL: bind()=");
        print_dec(i64::from(rc));
        print_char(b'\n');
        let _ = close_socket(fd);
        return;
    }

    // 宿主回显端点 fd00::1:9999 (链路前缀由 RA 下发 fd00::/64).
    let mut remote = SockaddrIn6 {
        sin6_family: u16::try_from(AF_INET6).expect("AF_INET6 超出 u16"),
        sin6_port: ECHO_PORT.to_be(),
        sin6_flowinfo: 0,
        sin6_addr: In6Addr { s6_addr: [0u8; 16] },
        sin6_scope_id: 0,
    };
    remote.sin6_addr.s6_addr[0] = 0xfd;
    remote.sin6_addr.s6_addr[15] = 0x01;

    let payload = b"EDGINE6";
    let mut tries: u32 = 0;
    loop {
        let n = sendto(
            fd,
            payload.as_ptr(),
            payload.len(),
            0,
            (&raw const remote).cast::<u8>(),
            SOCKADDR_IN6_LEN,
        );
        if n == isize::try_from(payload.len()).expect("探针载荷长度超出 isize") {
            break;
        }
        tries += 1;
        if tries >= MAX_TRIES {
            println("[net6] FAIL: sendto() timeout (SLAAC 地址未就绪?)");
            let _ = close_socket(fd);
            return;
        }
        delay_ms(50);
    }
    println("[net6] TX ok: EDGINE6 sent to [fd00::1]:9999");

    // 等待宿主回显 (本探针以 recv() 收取, 不经 recvfrom 回写对端地址; D9 后
    // recvfrom 已回填 src, 其确定性由 udp_connect_probe 与内核契约测试覆盖).
    let mut buf = [0u8; 64];
    let mut recvs: u32 = 0;
    loop {
        let n = recv(fd, buf.as_mut_ptr(), buf.len(), 0);
        if n > 0 {
            let got = usize::try_from(n).expect("已确认 n > 0");
            if got == payload.len() && buf[..got] == payload[..] {
                println("[net6] RX ok: circulated EDGINE6 echo verified");
            } else {
                print("[net6] FAIL: echo mismatch len=");
                print_dec(n as i64);
                print_char(b'\n');
            }
            let _ = close_socket(fd);
            return;
        }
        recvs += 1;
        if recvs >= MAX_TRIES {
            print("[net6] FAIL: recv() timeout (无回显)");
            let _ = close_socket(fd);
            return;
        }
        delay_ms(50);
    }
}

/// 用户态双栈 DNS 解析探针 (DNS 双栈 E1 端到端验证, 仅 `x86_64`).
///
/// 经 `EG_GETADDRINFO` 解析 `test6.edgine` 的 AAAA 记录, 校验返回单个
/// `EgAddrInfo` (family=`AF_INET6`, addr=`fd00::53`). 依赖宿主 dnsmasq 经 `DHCPv6`
/// 选项 23 下发 IPv6 DNS 服务器 + 本地 AAAA 记录 (`qemu_slaac_test.sh` dhcpv6 模式);
/// SLAAC 模式无 DNS, 有界重试后 FAIL 并继续 (与 `ipv6_udp_probe` 同款容错).
#[cfg(target_arch = "x86_64")]
fn dns_getaddrinfo_probe() {
    // 期望 AAAA 记录 fd00::53 (与 qemu_slaac_test.sh dnsmasq address= 约定一致).
    const EXPECT_ADDR: [u8; 16] = [0xfd, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x53];
    // DHCPv6 bound + 选项 23 DNS 学习需留出等待窗口 (每轮 50ms).
    const MAX_TRIES: u32 = 120;

    let name = b"test6.edgine";
    let mut info = EgAddrInfo {
        family: 0,
        addr: [0u8; 16],
    };
    let mut tries: u32 = 0;
    loop {
        let rc = getaddrinfo(name, &mut info);
        if rc == 0 {
            if info.family == EG_AF_INET6 && info.addr == EXPECT_ADDR {
                println("[dns6] AAAA ok: test6.edgine -> fd00::53");
            } else {
                print("[dns6] FAIL: unexpected family=");
                print_dec(i64::from(info.family));
                print_char(b'\n');
            }
            return;
        }
        tries += 1;
        if tries >= MAX_TRIES {
            print("[dns6] FAIL: getaddrinfo()=");
            print_dec(rc);
            print_char(b'\n');
            return;
        }
        delay_ms(50);
    }
}

/// `DHCPv6` 运行时策略配置面探针 (#298): set/get 往返 + `enabled` 开关 + 非法拒收.
///
/// 纯配置 syscall, 不依赖网络就绪 / 不占用户 fd, 双架构确定性强. 五腿:
/// 1. 读默认 (`enabled=1` / `SOL_TIMEOUT=1s` / `SOL_MAX_RT=3600s`, RFC 7083);
/// 2. 写自定义配置回读逐字段往返; 3. `enabled=0` 关闭开关回读;
/// 4. `enabled=2` 与 `sol_timeout=0` 均须 `-EINVAL`; 5. 恢复基线配置.
///
/// 末尾恢复步骤 1 读得的基线 (`enabled=1`), 不扰动后续 `DHCPv6` bound / DNS 探针.
fn dhcpv6_policy_probe() {
    const EINVAL: i64 = 22;

    let mut baseline = EgDhcpv6Policy::default();
    let rc = dhcpv6_get_policy(&mut baseline);
    if rc != 0 {
        print("[dhcpv6-policy] FAIL: get()=");
        print_dec(rc);
        print_char(b'\n');
        return;
    }
    if baseline.enabled != 1
        || baseline.sol_timeout_ms != 1_000
        || baseline.sol_max_rt_ms != 3_600_000
    {
        println("[dhcpv6-policy] FAIL: default mismatch");
        return;
    }

    let mut want = baseline;
    want.sol_timeout_ms = 2_000;
    want.max_retries = 16;
    want.renew_t1_ratio = 4_000;
    if dhcpv6_set_policy(&want) != 0 {
        println("[dhcpv6-policy] FAIL: set(custom)");
        return;
    }
    let mut got = EgDhcpv6Policy::default();
    if dhcpv6_get_policy(&mut got) != 0 || got != want {
        println("[dhcpv6-policy] FAIL: round-trip");
        return;
    }

    want.enabled = 0;
    if dhcpv6_set_policy(&want) != 0 {
        println("[dhcpv6-policy] FAIL: set(disabled)");
        return;
    }
    if dhcpv6_get_policy(&mut got) != 0 || got.enabled != 0 {
        println("[dhcpv6-policy] FAIL: enabled gate");
        return;
    }

    let mut bad = want;
    bad.enabled = 2;
    if dhcpv6_set_policy(&bad) != -EINVAL {
        println("[dhcpv6-policy] FAIL: enabled=2 not rejected");
        return;
    }
    bad = want;
    bad.enabled = 1;
    bad.sol_timeout_ms = 0;
    if dhcpv6_set_policy(&bad) != -EINVAL {
        println("[dhcpv6-policy] FAIL: sol_timeout=0 not rejected");
        return;
    }

    if dhcpv6_set_policy(&baseline) != 0 {
        println("[dhcpv6-policy] FAIL: restore baseline");
        return;
    }
    println("[dhcpv6-policy] PASS: round-trip+enabled+reject");
}

/// 用户态 UDP 连接态探针 (P4 D9 端到端验证, 仅 `x86_64`).
///
/// 验证 D9 UDP 连接态语义 (纯本地状态, 无需对端应答, 故确定性强):
/// 1. `socket(AF_INET, SOCK_DGRAM)` 建 IPv4 UDP socket;
/// 2. `connect` 到 slirp 网关 `10.0.2.2:53` — 登记 remote 端点 + 自动 bind 临时端口;
/// 3. `getpeername` 回读对端 == 登记的 `10.0.2.2:53` (纯本地 remote 表);
/// 4. `getsockname` 回读本地端口非 0 (connect 触发临时端口分配).
///
/// 须在 echo 子进程 fork **之前**同步完成并释放 fd (smoltcp FD 位图全局共享).
#[cfg(target_arch = "x86_64")]
fn udp_connect_probe() {
    // sockaddr_in 定长布局: 2+2+4+8 = 16 字节.
    const SOCKADDR_IN_LEN: u32 = 16;

    let fd = socket(AF_INET, SOCK_DGRAM, IPPROTO_UDP);
    if fd < 0 {
        print("[udp] FAIL: socket()=");
        print_dec(i64::from(fd));
        print_char(b'\n');
        return;
    }

    // slirp 网关 10.0.2.2:53 — sin_family 主机序 (NE), sin_port 网络序 (BE).
    let peer = SockaddrIn {
        sin_family: u16::try_from(AF_INET).expect("AF_INET 超出 u16"),
        sin_port: 53u16.to_be(),
        sin_addr: InAddr {
            s_addr: [10, 0, 2, 2],
        },
        sin_zero: [0u8; 8],
    };
    let rc = connect(fd, (&raw const peer).cast::<u8>(), SOCKADDR_IN_LEN);
    if rc != 0 {
        print("[udp] FAIL: connect()=");
        print_dec(i64::from(rc));
        print_char(b'\n');
        let _ = close_socket(fd);
        return;
    }
    println("[udp] CONNECT ok (remote registered)");

    // getpeername 回读对端, 校验与登记一致 (读 remote 端点表, 无网络依赖).
    let mut gp = SockaddrIn {
        sin_family: 0,
        sin_port: 0,
        sin_addr: InAddr { s_addr: [0u8; 4] },
        sin_zero: [0u8; 8],
    };
    let mut glen = SOCKADDR_IN_LEN;
    let rc = getpeername(fd, (&raw mut gp).cast::<u8>(), &raw mut glen);
    if rc == 0 && gp.sin_addr.s_addr == [10, 0, 2, 2] && gp.sin_port == 53u16.to_be() {
        println("[udp] PEERNAME ok (matches connect peer)");
    } else {
        print("[udp] FAIL: getpeername rc=");
        print_dec(i64::from(rc));
        print_char(b'\n');
    }

    // getsockname 回读本地临时端口 (connect 自动 bind).
    let mut gs = SockaddrIn {
        sin_family: 0,
        sin_port: 0,
        sin_addr: InAddr { s_addr: [0u8; 4] },
        sin_zero: [0u8; 8],
    };
    let mut slen = SOCKADDR_IN_LEN;
    let rc = getsockname(fd, (&raw mut gs).cast::<u8>(), &raw mut slen);
    if rc == 0 && gs.sin_port != 0 {
        print("[udp] SOCKNAME ok (ephemeral port=");
        print_dec(i64::from(u16::from_be(gs.sin_port)));
        println(")");
    } else {
        print("[udp] FAIL: getsockname rc=");
        print_dec(i64::from(rc));
        print_char(b'\n');
    }
    let _ = close_socket(fd);
}

/// 用户态组播成员管理探针 (P6 / D11 端到端验证, 仅 `x86_64`).
///
/// IPv4 腿一次跑通组播全链路 (per-socket 引用计数 → iface 组表 → IGMP 报告 →
/// L3 RX 过滤 → UDP 端口匹配投递 → 退组):
/// 1. `socket(AF_INET, SOCK_DGRAM)` → `bind` `0.0.0.0:7890` (组播 dst 免地址匹配,
///    只看端口);
/// 2. `setsockopt(IPPROTO_IP, IP_ADD_MEMBERSHIP, ip_mreq{239.255.42.42, ANY})` → 0,
///    内核据此请求 iface 入组并开始发 IGMP 报告;
/// 3. 重复加入同一 slot 同一组 → `-EADDRINUSE(98)` (per-socket 成员位图的 ABI 边界);
/// 4. 有界重试 `recv` 收取宿主注入的组播报文并校验载荷;
/// 5. `IP_DROP_MEMBERSHIP` → 0, 再退一次 → `-EADDRNOTAVAIL(99)` (非成员退组).
///
/// IPv6 腿 (`ff3e::…:42`) 只验 ABI: `IPPROTO_IPV6` level 命中 + level/optname
/// 不成对时返 `-ENOPROTOOPT(92)`; MLD 无宿主注帧路径, 故不收数据.
///
/// 拓扑前提: QEMU 走 `-netdev socket,udp=…` 非 slirp (无 DHCP/RA) → 内核落回
/// `FALLBACK_IPV4` 静态地址; 该路径不参与常规启动的里程碑断言.
///
/// 须在 echo 子进程 fork **之前** 同步完成并释放 fd (smoltcp FD 位图全局共享).
#[cfg(target_arch = "x86_64")]
fn mcast_probe() {
    // 两腿各自独立收口: IPv4 腿 (socket/bind/入组) 失败时不再跑 IPv6 腿,
    // 与拆分前的 `return` 语义一致.
    if mcast_probe_v4() {
        mcast_probe_v6();
    }
}

/// IPv4 组播腿 (总述见 `mcast_probe`): 返回 `false` 表示 socket/bind/入组失败.
#[cfg(target_arch = "x86_64")]
fn mcast_probe_v4() -> bool {
    // 组播接收端口与组地址, 与 scripts/qemu_mcast_test.sh 注入帧逐字一致.
    const MCAST_PORT: u16 = 7890;
    const MCAST_GROUP: [u8; 4] = [239, 255, 42, 42];
    const PAYLOAD: &[u8] = b"EDGEMCAST";
    // sockaddr_in 定长布局: 2+2+4+8 = 16 字节.
    const SOCKADDR_IN_LEN: u32 = 16;
    // Linux errno: 重复加入 EADDRINUSE(98) / 非成员退组 EADDRNOTAVAIL(99).
    const EADDRINUSE: i32 = 98;
    const EADDRNOTAVAIL: i32 = 99;
    // 有界重试轮数 (每轮 50ms, 共 1s 窗口): 注入端 (`scripts/qemu_mcast_test.sh`)
    // 每 250ms 送一帧, 1s 内已有 4 次命中机会, 足够验证入向组播投递.
    //
    // 不可随意放大 (实测 6s 窗口会让 `scripts/qemu_boot_test.sh` 的 TCP 回显 e2e
    // 从 12/12 通过退化为 8/13 失败): 本探针跑在 `tcp_echo_server` fork 之前, 窗口
    // 直接决定监听 socket 就绪时刻与后续入向连接能否被 `accept`. 抖动根因已定论:
    // EEVDF 时基背离 + 运行队列记账泄漏导致的秒级饥饿 (本窗口只是放大器), 详见
    // 详见 docs/plan/net-e2e-tcp-echo-flakiness.md.
    const MAX_TRIES: u32 = 20;

    let fd = socket(AF_INET, SOCK_DGRAM, IPPROTO_UDP);
    if fd < 0 {
        print("[mcast] FAIL: socket()=");
        print_dec(i64::from(fd));
        print_char(b'\n');
        return false;
    }
    // 阻塞 recv 会挂死有界重试轮询 (P5b 起 socket 默认阻塞), 必须置非阻塞.
    let _ = fcntl(fd, F_SETFL, O_NONBLOCK as u64);

    // bind ANY:7890 — 不绑组地址 (POSIX 允许 ANY 收组播, smoltcp 对组播 dst 豁免地址匹配).
    let local = SockaddrIn {
        sin_family: u16::try_from(AF_INET).expect("AF_INET 超出 u16"),
        sin_port: MCAST_PORT.to_be(),
        sin_addr: InAddr { s_addr: [0u8; 4] },
        sin_zero: [0u8; 8],
    };
    if bind(fd, (&raw const local).cast::<u8>(), SOCKADDR_IN_LEN) < 0 {
        println("[mcast] FAIL: bind()");
        let _ = close_socket(fd);
        return false;
    }

    // ip_mreq: 组地址网络序 (裸 octets 本就是网络序), 接口 0.0.0.0 = 由内核选.
    let mreq = IpMreq {
        imr_multiaddr: InAddr {
            s_addr: MCAST_GROUP,
        },
        imr_interface: InAddr { s_addr: [0u8; 4] },
    };
    let mreq_ptr = (&raw const mreq).cast::<u8>();
    let mreq_len = u32::try_from(core::mem::size_of::<IpMreq>()).expect("结构体尺寸超出 u32");
    let rc = setsockopt(fd, IPPROTO_IP, IP_ADD_MEMBERSHIP, mreq_ptr, mreq_len);
    if rc != 0 {
        print("[mcast] FAIL: ADD_MEMBERSHIP rc=");
        print_dec(i64::from(rc));
        print_char(b'\n');
        let _ = close_socket(fd);
        return false;
    }
    println("[mcast] JOIN ok (iface group table entry armed)");

    // 引用计数 ABI 边界: 同一 socket 重复加同一组 → EADDRINUSE, 不二次动 iface.
    let rc = setsockopt(fd, IPPROTO_IP, IP_ADD_MEMBERSHIP, mreq_ptr, mreq_len);
    if rc == -EADDRINUSE {
        println("[mcast] DUP ok (EADDRINUSE)");
    } else {
        print("[mcast] FAIL: duplicate join rc=");
        print_dec(i64::from(rc));
        print_char(b'\n');
    }

    // 收取宿主注入的组播报文 (载荷逐字比对).
    let mut buf = [0u8; 64];
    let mut tries: u32 = 0;
    loop {
        let n = recv(fd, buf.as_mut_ptr(), buf.len(), 0);
        if n > 0 {
            let got = usize::try_from(n).expect("已确认 n > 0");
            if got == PAYLOAD.len() && buf[..got] == *PAYLOAD {
                println("[mcast] RX ok (multicast datagram delivered)");
            } else {
                print("[mcast] FAIL: payload mismatch len=");
                print_dec(n as i64);
                print_char(b'\n');
            }
            break;
        }
        tries += 1;
        if tries >= MAX_TRIES {
            println("[mcast] FAIL: recv() timeout (无注入帧?)");
            break;
        }
        delay_ms(50);
    }

    // 退组: 引用归零 → iface 拆组 + IGMP leave 报告.
    let rc = setsockopt(fd, IPPROTO_IP, IP_DROP_MEMBERSHIP, mreq_ptr, mreq_len);
    if rc == 0 {
        println("[mcast] DROP ok");
    } else {
        print("[mcast] FAIL: DROP_MEMBERSHIP rc=");
        print_dec(i64::from(rc));
        print_char(b'\n');
    }
    // 非成员再退 → EADDRNOTAVAIL (本 socket 位图已无该组, 不得误伤 iface 表).
    let rc = setsockopt(fd, IPPROTO_IP, IP_DROP_MEMBERSHIP, mreq_ptr, mreq_len);
    if rc == -EADDRNOTAVAIL {
        println("[mcast] NOENT ok (EADDRNOTAVAIL)");
    } else {
        print("[mcast] FAIL: second drop rc=");
        print_dec(i64::from(rc));
        print_char(b'\n');
    }
    let _ = close_socket(fd);

    true
}

/// IPv6 成员管理 ABI 腿 (总述见 `mcast_probe`).
///
/// IPv6 组播走 MLD 而非 IGMP, 宿主侧无对应注帧路径, 故本腿**不**验收发,
/// 只验 `IPPROTO_IPV6`(=41, IANA 永久分配) 这一 level 能否真实命中内核
/// 分支 —— 该值是纯 ABI, 取错 (曾误取 10) 会静默落 -ENOPROTOOPT(92),
/// 而 IPv4 腿完全不受影响, 无本腿则漂移无人发现.
#[cfg(target_arch = "x86_64")]
fn mcast_probe_v6() {
    const MCAST6_GROUP: [u8; 16] = [0xff, 0x3e, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x42];
    // Linux errno: 未知选项 ENOPROTOOPT(92).
    const ENOPROTOOPT: i32 = 92;

    let fd6 = socket(AF_INET6, SOCK_DGRAM, IPPROTO_UDP);
    if fd6 < 0 {
        print("[mcast] FAIL: socket(AF_INET6)=");
        print_dec(i64::from(fd6));
        print_char(b'\n');
        return;
    }
    let mreq6 = Ipv6Mreq {
        ipv6mr_multiaddr: In6Addr {
            s6_addr: MCAST6_GROUP,
        },
        ipv6mr_interface: 0,
    };
    let mreq6_ptr = (&raw const mreq6).cast::<u8>();
    let mreq6_len = u32::try_from(core::mem::size_of::<Ipv6Mreq>()).expect("结构体尺寸超出 u32");
    let rc = setsockopt(fd6, IPPROTO_IPV6, IPV6_ADD_MEMBERSHIP, mreq6_ptr, mreq6_len);
    if rc != 0 {
        print("[mcast] FAIL: IPV6_ADD_MEMBERSHIP rc=");
        print_dec(i64::from(rc));
        print_char(b'\n');
        let _ = close_socket(fd6);
        return;
    }
    println("[mcast] JOIN6 ok (level IPPROTO_IPV6=41 routed)");

    // level 与 optname 必须成对: IPv4 level + IPv6 optname → ENOPROTOOPT,
    // 不得误入 IPv6 分支 (误入会错读 20 字节 mreq 的前 4 字节当 IPv4 地址).
    let rc = setsockopt(fd6, IPPROTO_IP, IPV6_ADD_MEMBERSHIP, mreq6_ptr, mreq6_len);
    if rc == -ENOPROTOOPT {
        println("[mcast] LEVEL ok (ENOPROTOOPT)");
    } else {
        print("[mcast] FAIL: mismatched level rc=");
        print_dec(i64::from(rc));
        print_char(b'\n');
    }

    let rc = setsockopt(
        fd6,
        IPPROTO_IPV6,
        IPV6_DROP_MEMBERSHIP,
        mreq6_ptr,
        mreq6_len,
    );
    if rc == 0 {
        println("[mcast] DROP6 ok");
    } else {
        print("[mcast] FAIL: IPV6_DROP_MEMBERSHIP rc=");
        print_dec(i64::from(rc));
        print_char(b'\n');
    }
    let _ = close_socket(fd6);
}

/// 用户态 UDP 活体对端回填探针 (P4 D9 recvfrom 端到端验证, 仅 `x86_64`).
///
/// 补 `udp_connect_probe` 未覆盖的"活体收发腿": 经已连接 UDP socket 实际发出
/// 数据报并由宿主回显服务应答, 验证 `recvfrom` 回填真实对端地址 (syscall 层 U3
/// 透传 `src_ptr/src_len_ptr` + `sm_recvfrom` UDP 分支 `write_sockaddr`). 拓扑:
/// 1. `socket(AF_INET, SOCK_DGRAM)` → `connect` 到 slirp 网关 `10.0.2.2:9090`;
/// 2. `send` 载荷 (走 D9 登记的 remote 端点, 非 sendto);
/// 3. `recvfrom` 有界重试收取回显, 校验内容一致 + src 回填 == `10.0.2.2:9090`;
/// 4. 里程碑 `[udp] RECVFROM src ok` 仅在宿主回显服务应答时出现; 普通启动无
///    应答者, 有界重试后打印 FAIL 并继续 (与 `ipv6_udp_probe` 同款容错, 不断言 FAIL).
///
/// 须在 echo 子进程 fork **之前**同步完成并释放 fd (smoltcp FD 位图全局共享).
#[cfg(target_arch = "x86_64")]
fn udp_echo_probe() {
    // 宿主回显端口 (slirp 网关侧), 与 scripts/qemu_boot_test.sh e2e UDP 服务约定一致.
    const ECHO_PORT: u16 = 9090;
    // sockaddr_in 定长布局: 2+2+4+8 = 16 字节.
    const SOCKADDR_IN_LEN: u32 = 16;
    // 有界重试轮数 (每轮 50ms, 共 2s 窗口). 宿主服务先于 QEMU 起, 首轮即命中;
    // 无应答者 (普通启动) 时以最小代价收敛到 FAIL.
    const MAX_TRIES: u32 = 40;

    let fd = socket(AF_INET, SOCK_DGRAM, IPPROTO_UDP);
    if fd < 0 {
        print("[udp] FAIL: echo socket()=");
        print_dec(i64::from(fd));
        print_char(b'\n');
        return;
    }
    // 同 ipv6_udp_probe: recvfrom 有界重试需非阻塞 (P5b 默认阻塞会使无应答时挂死).
    let _ = fcntl(fd, F_SETFL, O_NONBLOCK as u64);

    let peer = SockaddrIn {
        sin_family: u16::try_from(AF_INET).expect("AF_INET 超出 u16"),
        sin_port: ECHO_PORT.to_be(),
        sin_addr: InAddr {
            s_addr: [10, 0, 2, 2],
        },
        sin_zero: [0u8; 8],
    };
    if connect(fd, (&raw const peer).cast::<u8>(), SOCKADDR_IN_LEN) != 0 {
        println("[udp] FAIL: echo connect()");
        let _ = close_socket(fd);
        return;
    }

    // send 走 D9 登记的 remote 端点 (无显式 dest); UDP 非阻塞投递, 有界重试至链路就绪.
    let payload = b"EDGINE-UDP";
    let mut tries = 0u32;
    loop {
        let n = send(fd, payload.as_ptr(), payload.len(), 0);
        if n == isize::try_from(payload.len()).expect("探针载荷长度超出 isize") {
            break;
        }
        tries += 1;
        if tries >= MAX_TRIES {
            println("[udp] FAIL: echo send() timeout");
            let _ = close_socket(fd);
            return;
        }
        delay_ms(50);
    }

    // recvfrom 收取回显 + 回填对端地址 (非阻塞语义, 有界重试让出 CPU 供周期 poll).
    let mut buf = [0u8; 64];
    let mut src = SockaddrIn {
        sin_family: 0,
        sin_port: 0,
        sin_addr: InAddr { s_addr: [0u8; 4] },
        sin_zero: [0u8; 8],
    };
    let mut srclen = SOCKADDR_IN_LEN;
    let mut recvs = 0u32;
    loop {
        let n = recvfrom(
            fd,
            buf.as_mut_ptr(),
            buf.len(),
            0,
            (&raw mut src).cast::<u8>(),
            &raw mut srclen,
        );
        if n > 0 {
            let got = usize::try_from(n).expect("已确认 n > 0");
            if got == payload.len()
                && buf[..got] == payload[..]
                && src.sin_addr.s_addr == [10, 0, 2, 2]
                && src.sin_port == ECHO_PORT.to_be()
            {
                println("[udp] RECVFROM src ok (peer backfilled = 10.0.2.2:9090)");
            } else {
                print("[udp] FAIL: echo mismatch len=");
                print_dec(n as i64);
                print_char(b'\n');
            }
            let _ = close_socket(fd);
            return;
        }
        recvs += 1;
        if recvs >= MAX_TRIES {
            println("[udp] FAIL: echo recvfrom() timeout (no responder)");
            let _ = close_socket(fd);
            return;
        }
        delay_ms(50);
    }
}

/// 单条已建立连接的处理: NODELAY round-trip → poll 就绪位 → 一次性回显 →
/// `shutdown(SHUT_WR)` 半关 → `close` 归还 FD (总述见 `tcp_echo_server`).
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn tcp_echo_conn(conn: i32, poll_ms: i64, max_recv_tries: u32) {
    print("[tcp] Connection accepted fd=");
    print_dec(i64::from(conn));
    print_char(b'\n');

    // D8: TCP_NODELAY setsockopt → getsockopt round-trip (关 Nagle → 读回 1).
    let nodelay: i32 = 1;
    let sret = setsockopt(
        conn,
        IPPROTO_TCP,
        TCP_NODELAY,
        (&raw const nodelay).cast::<u8>(),
        u32::try_from(core::mem::size_of::<i32>()).expect("结构体尺寸超出 u32"),
    );
    let mut got: i32 = 0;
    let mut got_len: u32 = u32::try_from(core::mem::size_of::<i32>()).expect("结构体尺寸超出 u32");
    let gret = getsockopt(
        conn,
        IPPROTO_TCP,
        TCP_NODELAY,
        (&raw mut got).cast::<u8>(),
        &raw mut got_len,
    );
    if sret == 0 && gret == 0 && got == 1 {
        println("[tcp] NODELAY roundtrip ok");
    } else {
        print("[tcp] FAIL: NODELAY set=");
        print_dec(i64::from(sret));
        print(" get=");
        print_dec(i64::from(gret));
        print(" val=");
        print_dec(i64::from(got));
        print_char(b'\n');
    }

    // D8b: 用户态 poll 取真实 socket 就绪位 (Smoltcp 路由 → sm_socket_poll).
    // 内核 poll 为单次扫描非阻塞, 故有界轮询直到 POLLIN 置位 (数据到达).
    let mut pfd = [PollFd {
        fd: conn,
        events: POLLIN,
        revents: 0,
    }];
    let mut poll_hits: u32 = 0;
    loop {
        let pr = poll(&mut pfd, 0);
        if pr > 0 && (pfd[0].revents & POLLIN) != 0 {
            break;
        }
        poll_hits += 1;
        if poll_hits >= max_recv_tries {
            break;
        }
        delay_ms(poll_ms);
    }
    print("[tcp] POLLIN revents=");
    print_dec(i64::from(pfd[0].revents));
    print_char(b'\n');

    // 一次性回显: recv 有界重试直至取到数据. `0` 表示"暂无数据"
    // (非对端关闭 —— TCP recv 无数据与 EOF 均返回 0), 让出 CPU 后重试.
    let mut buf = [0u8; 256];
    let mut tries: u32 = 0;
    loop {
        let n = recv(conn, buf.as_mut_ptr(), buf.len(), 0);
        if n > 0 {
            let len = usize::try_from(n).expect("已确认 n > 0");
            let sent = send(conn, buf.as_ptr(), len, 0);
            if sent == n {
                print("[tcp] Echo ok len=");
                print_dec(n as i64);
                print_char(b'\n');
            } else {
                print("[tcp] FAIL: send()=");
                print_dec(sent as i64);
                print_char(b'\n');
            }
            break;
        }
        if n == 0 {
            tries += 1;
            if tries >= max_recv_tries {
                println("[tcp] recv timeout (no data)");
                break;
            }
            delay_ms(poll_ms);
            continue;
        }
        // 其它负值 (如 -E_CONNRESET): 连接已关闭, 结束本连接.
        print("[tcp] FAIL: recv()=");
        print_dec(n as i64);
        print_char(b'\n');
        break;
    }
    // D7: shutdown(SHUT_WR) 半关 — 触发主动关闭 (发 FIN) 但保留 socket/FD,
    // 区别 close 的完全回收; 验证 shutdown ≠ close 语义 (syscall 返 0).
    let shut = shutdown(conn, SHUT_WR);
    if shut == 0 {
        println("[tcp] SHUTDOWN_WR ok");
    } else {
        print("[tcp] FAIL: shutdown()=");
        print_dec(i64::from(shut));
        print_char(b'\n');
    }
    let _ = close_socket(conn);
    println("[tcp] Connection closed");
}

/// 用户态 TCP echo 服务端 (P3 D6 端到端验证, 仅自测载荷启动).
///
/// 常驻子进程: 监听 `0.0.0.0:80`, 循环 `accept` 已建立连接并原样回显.
/// 用途是端到端验证 D6 "先建后换" 交接语义 ——
/// 1. 连续多次入站连接下**监听槽持续可用** (每次 accept 后监听 fd 仍可再 accept);
/// 2. 连接处理完 `close_socket` 后 FD 归还, 可被下一次 `accept` 复用 (FD 回收).
///
/// 驱动方为 `scripts/qemu_boot_test.sh` 的端到端阶段: `x86_64` 硬门禁腿以
/// `-netdev user,...,hostfwd=tcp::8080-:80` 启动 QEMU, 宿主客户端连
/// `localhost:8080`; aarch64 软观测腿用 `tcp::8081-:80` (P-32 放行, 接档位2
/// T1 观测). 均由 slirp 转发到 guest `:80` 触发本服务.
///
/// 语义要点: 内核 TCP `recv` 在**无数据**与**对端关闭(EOF)**两种情况都返回
/// `0` (smoltcp `recv_slice` 对已建立但 rx 缓冲为空的连接返回 `Ok(0)`),
/// 二者无法区分; 仅在连接已关闭时返回 `-E_CONNRESET`. 故每连接采取
/// **一次性回显**: `recv` 有界重试 (`0` 视为"暂无数据", 让出 CPU 供定时器
/// IRQ 推进 smoltcp 周期 poll) 直到取到数据 → `send` 原样回显 → `shutdown` +
/// `close` (尾包排空由内核 `sm_close` 的"close → 排空 egress → remove"三步序
/// 负责, 用户态不再预留发送窗口 —— S-4). 本函数永不返回 (常驻), 失败路径以
/// 忙等驻留 (不改变既有 APS-05/KPTI-09 断言).
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn tcp_echo_server() -> ! {
    // 监听端口与脚本 hostfwd (`tcp::8080-:80`) 及 Makefile `QEMU_NET` 约定一致.
    const PORT: u16 = 80;
    // sockaddr_in 定长布局: 2+2+4+8 = 16 字节.
    const SOCKADDR_IN_LEN: u32 = 16;
    // accept 无就绪连接时的返回值 (EAGAIN, 非阻塞语义).
    const E_AGAIN: i32 = -11;
    // 重试节流间隔 (ms): 让出 CPU 供定时器 IRQ 推进网络 poll.
    const POLL_MS: i64 = 5;
    // 单连接等待数据的最大重试轮数 (每轮 POLL_MS); 超时则放弃该连接.
    const MAX_RECV_TRIES: u32 = 200;

    let fd = socket(AF_INET, SOCK_STREAM, IPPROTO_TCP);
    if fd < 0 {
        print("[tcp] FAIL: socket()=");
        print_dec(i64::from(fd));
        print_char(b'\n');
        busy_wait(b'!');
    }

    // 允许快速重绑 (TIME_WAIT 残留), 与 httpsrv 一致.
    let opt: i32 = 1;
    let _ = setsockopt(
        fd,
        SOL_SOCKET,
        SO_REUSEADDR,
        (&raw const opt).cast::<u8>(),
        u32::try_from(core::mem::size_of::<i32>()).expect("结构体尺寸超出 u32"),
    );

    // 通配绑定 0.0.0.0:80 — sin_family 主机序 (NE), sin_port 网络序 (BE).
    let local = SockaddrIn {
        sin_family: u16::try_from(AF_INET).expect("AF_INET 超出 u16"),
        sin_port: PORT.to_be(),
        sin_addr: InAddr { s_addr: [0u8; 4] },
        sin_zero: [0u8; 8],
    };
    let rc = bind(fd, (&raw const local).cast::<u8>(), SOCKADDR_IN_LEN);
    if rc < 0 {
        print("[tcp] FAIL: bind()=");
        print_dec(i64::from(rc));
        print_char(b'\n');
        busy_wait(b'!');
    }

    let rc = listen(fd, 5);
    if rc < 0 {
        print("[tcp] FAIL: listen()=");
        print_dec(i64::from(rc));
        print_char(b'\n');
        busy_wait(b'!');
    }
    println("[tcp] Listening on 0.0.0.0:80");

    // 常驻 accept 循环: D6 先建后换保证监听 fd 在每次交接后仍可继续 accept.
    loop {
        let conn = accept(fd, core::ptr::null_mut(), core::ptr::null_mut());
        if conn < 0 {
            if conn == E_AGAIN {
                // 尚无连接完成三次握手: 让出 CPU 后重试 (非阻塞语义).
                delay_ms(POLL_MS);
                continue;
            }
            print("[tcp] FAIL: accept()=");
            print_dec(i64::from(conn));
            print_char(b'\n');
            delay_ms(POLL_MS);
            continue;
        }
        tcp_echo_conn(conn, POLL_MS, MAX_RECV_TRIES);
    }
}

/// 不 yield 的忙等 (APS-05 / echo 失败驻留): 仅低频发 syscall (打印 `mark`,
/// 上限 8 次), 之后静默自增 —— 目的是让本核长期持有可运行用户任务并停留在 EL0.
fn busy_wait(mark: u8) -> ! {
    let mut i: u64 = 0;
    let mut printed: u32 = 0;
    loop {
        i = i.wrapping_add(1);
        if printed < 8 && i.is_multiple_of(4_000_000) {
            print_char(mark);
            printed += 1;
        }
    }
}

// ============================================================================
// GFX-4: UDS SCM_RIGHTS + memfd 共享缓冲双进程探针
// ============================================================================

/// GFX-4 探针页大小与共享缓冲长度 (2 页).
const GFX4_PAGE: usize = 4096;
/// GFX-4 共享缓冲总字节数.
const GFX4_LEN: usize = 2 * GFX4_PAGE;
/// Linux `AF_UNIX`.
const GFX4_AF_UNIX: i32 = 1;

/// 构造只含一条 `SCM_RIGHTS` cmsg 的控制缓冲.
fn gfx4_fill_fd_cmsg(ctrl: &mut [u8; 20], fd: i32) {
    ctrl[0..8].copy_from_slice(&20u64.to_ne_bytes());
    ctrl[8..12].copy_from_slice(&1i32.to_ne_bytes());
    ctrl[12..16].copy_from_slice(&1i32.to_ne_bytes());
    ctrl[16..20].copy_from_slice(&fd.cast_unsigned().to_ne_bytes());
}

/// 解析一条 `SCM_RIGHTS` cmsg; 无/畸形/截断返回 `None`.
fn gfx4_parse_fd_cmsg(ctrl: &[u8], controllen: usize) -> Option<i32> {
    if controllen < 20 || ctrl.len() < 20 {
        return None;
    }
    let cmsg_len = u64::from_ne_bytes(ctrl[0..8].try_into().ok()?);
    let level = i32::from_ne_bytes(ctrl[8..12].try_into().ok()?);
    let typ = i32::from_ne_bytes(ctrl[12..16].try_into().ok()?);
    if cmsg_len != 20 || level != 1 || typ != 1 {
        return None;
    }
    let raw = u32::from_ne_bytes(ctrl[16..20].try_into().ok()?);
    Some(i32::from_ne_bytes(raw.to_ne_bytes()))
}

/// 发一条带单个 `SCM_RIGHTS` fd 的数据 (1 字节).
fn gfx4_send_fd(sock: i32, byte: u8, fd: i32) -> isize {
    let mut data = [byte];
    let mut iov = userlib::sys::Iovec {
        iov_base: data.as_mut_ptr(),
        iov_len: 1,
    };
    let mut ctrl = [0u8; 20];
    gfx4_fill_fd_cmsg(&mut ctrl, fd);
    let msg = userlib::sys::Msghdr {
        msg_name: core::ptr::null_mut(),
        msg_namelen: 0,
        msg_iov: core::ptr::from_mut(&mut iov),
        msg_iovlen: 1,
        msg_control: ctrl.as_mut_ptr(),
        msg_controllen: ctrl.len(),
        msg_flags: 0,
    };
    userlib::sys::sendmsg(sock, &raw const msg, 0)
}

/// 接收 1 字节与可选 fd/截断标志的聚合结果.
struct Gfx4Recv {
    rc: isize,
    byte: u8,
    fd: Option<i32>,
    control_len: usize,
    ctrunc: bool,
}

/// 接收 1 字节到 `out`, 控制缓冲写入 `ctrl` (最多 `ctrl_cap` 字节).
fn gfx4_recv_fd(sock: i32, ctrl: &mut [u8], ctrl_cap: usize, flags: i32) -> Gfx4Recv {
    let mut out = [0u8; 1];
    let mut iov = userlib::sys::Iovec {
        iov_base: out.as_mut_ptr(),
        iov_len: 1,
    };
    let mut msg = userlib::sys::Msghdr {
        msg_name: core::ptr::null_mut(),
        msg_namelen: 0,
        msg_iov: core::ptr::from_mut(&mut iov),
        msg_iovlen: 1,
        msg_control: ctrl.as_mut_ptr(),
        msg_controllen: ctrl_cap,
        msg_flags: 0,
    };
    let rc = userlib::sys::recvmsg(sock, &raw mut msg, flags);
    Gfx4Recv {
        rc,
        byte: out[0],
        fd: gfx4_parse_fd_cmsg(ctrl, msg.msg_controllen),
        control_len: msg.msg_controllen,
        ctrunc: (msg.msg_flags.cast_unsigned() & 0x8) != 0,
    }
}

/// 向整块映射填充字节.
fn gfx4_fill(addr: u64, len: usize, value: u8) {
    let mut i = 0usize;
    while i < len {
        // SAFETY: `addr` 是长度 `len` 的有效共享映射; 逐字节写入不越界.
        unsafe {
            core::ptr::write_volatile((addr + i as u64) as *mut u8, value);
        }
        i += 1;
    }
}

/// 构造 `cmsg_len` 未按 4 字节对齐的非法控制消息并发送.
fn gfx4_send_bad_control(sock: i32) -> isize {
    let mut data = *b"X";
    let mut iov = userlib::sys::Iovec {
        iov_base: data.as_mut_ptr(),
        iov_len: 1,
    };
    let mut ctrl = [0u8; 20];
    gfx4_fill_fd_cmsg(&mut ctrl, 0);
    ctrl[0..8].copy_from_slice(&18u64.to_ne_bytes());
    let msg = userlib::sys::Msghdr {
        msg_name: core::ptr::null_mut(),
        msg_namelen: 0,
        msg_iov: core::ptr::from_mut(&mut iov),
        msg_iovlen: 1,
        msg_control: ctrl.as_mut_ptr(),
        msg_controllen: ctrl.len(),
        msg_flags: 0,
    };
    userlib::sys::sendmsg(sock, &raw const msg, 0)
}

/// 子进程侧: 关闭继承的父端 fd, 接收 memfd 并映射写入图案, 返回 0 成功.
fn gfx4_child(parent_sock: i32, sock: i32, inherited_map: u64) -> i32 {
    use userlib::sys::{
        MAP_SHARED, PROT_READ, PROT_WRITE, fs_close, fs_read, lseek, mmap, munmap, sched_yield,
        send,
    };
    let _ = fs_close(parent_sock);
    let mut ctrl = [0u8; 20];
    // 父端可能在子进程启动前已排队, 非阻塞轮询有限次.
    let mut spins = 0u32;
    let got = loop {
        let current = gfx4_recv_fd(sock, &mut ctrl, 20, 0);
        if current.rc != -11 || spins > 100_000 {
            break current;
        }
        spins += 1;
        sched_yield();
    };
    if got.rc != 1 || got.byte != b'S' || got.ctrunc || got.control_len < 20 {
        return 11;
    }
    let Some(rfd) = got.fd else {
        return 12;
    };
    if rfd < 0 {
        return 13;
    }
    if munmap(inherited_map, GFX4_LEN as u64) != 0 {
        return 14;
    }
    let map = mmap(
        0,
        GFX4_LEN as u64,
        PROT_READ | PROT_WRITE,
        MAP_SHARED,
        rfd,
        0,
    );
    if map <= 0 {
        return 15;
    }
    let map_addr = map.cast_unsigned();
    // SAFETY: map_addr 为刚建立的两页共享映射.
    let init_ok = unsafe {
        core::ptr::read_volatile(map_addr as *const u8) == 0x11
            && core::ptr::read_volatile((map_addr + GFX4_PAGE as u64) as *const u8) == 0x22
    };
    if !init_ok {
        return 16;
    }
    gfx4_fill(map_addr, 1, 0x3C);
    gfx4_fill(map_addr + GFX4_PAGE as u64, 1, 0xC3);
    gfx4_fill(map_addr + (GFX4_LEN - 1) as u64, 1, 0x7E);
    // 文件 fd 读回必须看到映射写入 (同一共享页对象).
    if lseek(rfd, 0, 0) != 0 {
        return 17;
    }
    let mut tmp = [0u8; 2];
    if fs_read(rfd, &mut tmp) != 2 || tmp[0] != 0x3C || tmp[1] != 0x11 {
        return 18;
    }
    if fs_close(rfd) != 0 {
        return 19;
    }
    // fd 关闭后仍可经既有共享映射访问并改写.
    gfx4_fill(map_addr + 1, 1, 0x5A);
    if munmap(map_addr, GFX4_LEN as u64) != 0 {
        return 20;
    }
    let ack = *b"A";
    if send(sock, ack.as_ptr(), 1, 0) != 1 {
        return 21;
    }
    let _ = fs_close(sock);
    0
}

/// GFX-4 负控制: 非法 fd/畸形 cmsg/控制截断/fd 表满, 以及缺失路径不污染套接字.
fn gfx4_probe_negative(sv0: i32, sv1: i32, mfd: i32) -> Result<(), &'static str> {
    use userlib::sys::{dup_fd, fs_close};
    // 负控制 1: 非法源 fd 必须 EBADF 且不发送数据.
    if gfx4_send_fd(sv0, b'X', -1) != -9 {
        return Err("send_badfd");
    }
    // 负控制 2: cmsg_len 未对齐的畸形控制消息必须 EINVAL 且不发送数据.
    if gfx4_send_bad_control(sv0) != -22 {
        return Err("send_bad_cmsg");
    }
    let probe_byte = *b"X";
    if userlib::sys::send(sv0, probe_byte.as_ptr(), 1, 0) != 1 {
        return Err("send_after_bad_cmsg");
    }
    let mut flush = [0u8; 1];
    if recv_plain(sv1, &mut flush) != 1 || flush[0] != b'X' {
        return Err("send_bad_cmsg_dirty");
    }
    // 负控制 3: 接收控制缓冲过小 → 返回数据 + MSG_CTRUNC, fd 不泄漏给用户.
    if gfx4_send_fd(sv0, b'T', mfd) != 1 {
        return Err("send_trunc");
    }
    let mut small_ctrl = [0u8; 8];
    let got = gfx4_recv_fd(sv1, &mut small_ctrl, 8, 0);
    if got.rc != 1 || got.byte != b'T' || !got.ctrunc || got.control_len != 0 || got.fd.is_some() {
        return Err("recv_ctrunc");
    }
    // 负控制 4: 接收进程 fd 表满 → EMFILE, 消息消费且传入句柄被关闭.
    if gfx4_send_fd(sv0, b'F', mfd) != 1 {
        return Err("send_emfile");
    }
    let mut fill = [0i32; 64];
    let mut fill_n = 0usize;
    let mut emfile_seen = false;
    while fill_n < fill.len() {
        let dup = dup_fd(if sv0 >= 0 { sv0 } else { 0 });
        if dup < 0 {
            emfile_seen = dup == -24;
            break;
        }
        fill[fill_n] = dup;
        fill_n += 1;
    }
    if !emfile_seen {
        for &fd in &fill[..fill_n] {
            let _ = fs_close(fd);
        }
        return Err("fill_fd_table");
    }
    let mut full_ctrl = [0u8; 20];
    let full_got = gfx4_recv_fd(sv1, &mut full_ctrl, 20, 0);
    for &fd in &fill[..fill_n] {
        let _ = fs_close(fd);
    }
    if full_got.rc != -24 {
        return Err("recv_emfile");
    }
    Ok(())
}

/// GFX-4 探针主流程: 名字/共享映射/负控制 + 双进程共享读写.
fn gfx4_probe_inner() -> Result<(), &'static str> {
    use userlib::sys::{
        MAP_SHARED, PROT_READ, PROT_WRITE, fs_close, ftruncate, memfd_create, mmap, munmap,
        proc_exit, sched_yield, socketpair,
    };
    let mut sv = [0i32; 2];
    if socketpair(GFX4_AF_UNIX, SOCK_STREAM, 0, &mut sv) != 0 {
        return Err("socketpair");
    }
    let mfd = memfd_create(c"gfx4-server".as_ptr().cast::<u8>(), 0);
    if mfd < 0 {
        return Err("memfd_create");
    }
    if memfd_create(core::ptr::null(), 0) != -14 {
        return Err("memfd_null");
    }
    let mut longname = [b'A'; 301];
    longname[300] = 0;
    if memfd_create(longname.as_ptr(), 0) != -22 {
        return Err("memfd_long");
    }
    if memfd_create(c"gfx4-flags".as_ptr().cast::<u8>(), 8) != -22 {
        return Err("memfd_badflags");
    }
    let len_i64 = i64::try_from(GFX4_LEN).map_err(|_| "ftruncate_conv")?;
    if ftruncate(mfd, len_i64) != 0 {
        return Err("ftruncate");
    }
    let map = mmap(
        0,
        GFX4_LEN as u64,
        PROT_READ | PROT_WRITE,
        MAP_SHARED,
        mfd,
        0,
    );
    if map <= 0 {
        return Err("mmap_parent");
    }
    let map_addr = map.cast_unsigned();
    gfx4_fill(map_addr, GFX4_PAGE, 0x11);
    gfx4_fill(map_addr + GFX4_PAGE as u64, GFX4_PAGE, 0x22);

    gfx4_probe_negative(sv[0], sv[1], mfd)?;

    // 主路径: 父端排队 memfd 后关闭自身 mfd, 子进程只有接收 fd 才能访问共享内存.
    if gfx4_send_fd(sv[0], b'S', mfd) != 1 {
        return Err("send_main");
    }
    if fs_close(mfd) != 0 {
        return Err("close_parent_mfd");
    }
    let child = fork();
    if child == 0 {
        let rc = gfx4_child(sv[0], sv[1], map_addr);
        print("[GFX4] child rc=");
        print_dec(i64::from(rc));
        print_char(b'\n');
        proc_exit(i32::from(rc != 0));
    }
    let child_pid = i32::try_from(child).map_err(|_| "fork_conv")?;
    let _ = fs_close(sv[1]);
    // 子进程可能在排队消息到达前瞬时 EAGAIN, 这里让其自旋; 父进程阻塞 wait.
    let mut status = -1i32;
    let mut waited = 0u64;
    loop {
        let w = userlib::sys::wait_pid_status_nohang(child_pid, &mut status);
        if w == i64::from(child_pid) {
            break;
        }
        if w < 0 {
            return Err("wait_child");
        }
        waited += 1;
        if waited > 2_000_000 {
            return Err("wait_timeout");
        }
        sched_yield();
    }
    if status != 0 {
        return Err("child_status");
    }
    // 父进程 mfd 已关闭, 仅凭既有映射读取子进程写入的共享页.
    // SAFETY: map_addr 是仍有效的两页共享映射, 子进程已退出.
    let shared_ok = unsafe {
        core::ptr::read_volatile(map_addr as *const u8) == 0x3C
            && core::ptr::read_volatile((map_addr + 1) as *const u8) == 0x5A
            && core::ptr::read_volatile((map_addr + GFX4_PAGE as u64) as *const u8) == 0xC3
            && core::ptr::read_volatile((map_addr + (GFX4_LEN - 1) as u64) as *const u8) == 0x7E
    };
    if !shared_ok {
        return Err("parent_shared_read");
    }
    if munmap(map_addr, GFX4_LEN as u64) != 0 {
        return Err("munmap_parent");
    }
    let _ = fs_close(sv[0]);
    Ok(())
}

/// 无控制缓冲读取 1 字节 (用于清掉负控制中不期望的数据).
fn recv_plain(sock: i32, out: &mut [u8; 1]) -> isize {
    userlib::sys::recv(sock, out.as_mut_ptr(), 1, 0)
}

/// GFX-4 探针入口: 失败打印 `[GFX4] FAIL step=...`, 成功打印 PASS 标记.
fn gfx4_shm_probe(enabled: bool) {
    if !enabled {
        return;
    }
    match gfx4_probe_inner() {
        Ok(()) => println("[GFX4] PASS: scm_rights+memfd_shared+negative_lifecycle"),
        Err(step) => {
            print("[GFX4] FAIL step=");
            print(step);
            print_char(b'\n');
        }
    }
}

/// GFX-5: fork → exec `/opt/edgine-test/bin/gfx-probe` → 父进程收割.
///
/// 探针只在 `gfx-uapi` 标记存在时运行，本身不含合成器/生产 init 逻辑；
/// 父进程等待子进程退出状态 0 并打印汇总标记，供 QEMU 脚本消费.
fn gfx_uapi_probe(enabled: bool) {
    if !enabled {
        return;
    }
    let path: &[u8] = b"/opt/edgine-test/bin/gfx-probe\0";
    if !file_present(path) {
        println("[GFX5] SKIP: no gfx-probe carrier");
        return;
    }
    let child = fork();
    if child == 0 {
        let argv: [*const u8; 2] = [path.as_ptr().cast::<u8>(), core::ptr::null()];
        let _ = proc_exec(path, &argv, &[]);
        proc_exit(127);
    }
    let Ok(pid) = i32::try_from(child) else {
        println("[GFX5] FAIL: fork");
        return;
    };
    let mut status = 0i32;
    let reaped = wait_pid_status(pid, &mut status);
    if reaped == i64::from(pid) && status == 0 {
        println("[GFX5] PASS: drm_uapi_probe");
    } else {
        print("[GFX5] FAIL: status=");
        print_dec(i64::from(status));
        print_char(b'\n');
    }
}
