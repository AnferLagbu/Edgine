//! Edgine init 启动原语库.
//!
//! 生产 `init` 与测试 `init-test` 共用的一层：根切换、`/dev` 与 `/proc` 挂载、
//! 标准流安装、文件存在性探测、毫秒休眠与 PID 1 终态阻塞回收。探针本体不在此
//! crate —— 它们只属于 `init-test`，不得链接进生产镜像。

#![no_std]

use userlib::sys::{
    O_RDONLY, O_RDWR, Timespec, dup2_fd, env_pivot_root, fs_close, fs_mkdir, fs_mount, fs_open,
    fs_read, nanosleep, wait_pid,
};
use userlib::{print, print_char, print_dec, println};

/// `mkdir` 的 `EEXIST` 返回码 (内核 `Errno::Eexist = 17`, syscall 取负).
const EEXIST: i32 = 17;

/// 只读打开探测: 路径存在且可打开即真.
///
/// 测试载荷标记 (`/opt/edgine-test/share/selftest` 等) 与磁盘根探测都用它；只做 open+close，
/// 不读内容.
#[must_use]
pub fn file_present(path: &[u8]) -> bool {
    let fd = fs_open(path, O_RDONLY, 0);
    if fd < 0 {
        return false;
    }
    let _ = fs_close(fd);
    true
}

/// 毫秒级休眠 (探针重试节流 / echo 服务 poll 让渡): 以 `nanosleep` 让出 CPU,
/// 使周期网络 poll (timer IRQ) 得以推进 RA 处理与收发.
pub fn delay_ms(ms: i64) {
    let ts = Timespec {
        tv_sec: 0,
        tv_nsec: ms * 1_000_000,
    };
    let _ = nanosleep(&ts);
}

/// PID1 终态: 阻塞收割任意子进程; 无子进程时睡下, 不占核.
///
/// `wait4(-1)` 在内核侧走 `scheduler_block(WaitingForChild)` 真阻塞, 不是轮询;
/// 没有子进程时返回 `-ECHILD`, 用 `nanosleep` 让出 CPU.
pub fn idle_reap() -> ! {
    loop {
        let _ = wait_pid(-1);
        delay_ms(1_000);
    }
}

/// 在根定下来之后挂载生产 `/dev` (`DevFS`).
///
/// VFS 的挂载目标按最长前缀匹配, 而用户的 `/dev` 要经根前缀才落到真实路径:
/// 无盘时是 `/dev`, 带盘 pivot 后是 `/disk/dev`. 切根前挂会随旧根留在旧挂载下,
/// 切根后不可见; 故统一在根定下来之后挂一次, 且只挂一次 (`VFS_MAX_MOUNTS = 8`).
///
/// A-14 同口径三态: mkdir/mount/自证任一步失败打印 FAIL 并继续 (不 panic),
/// 判据由启动门禁消费 `[DEVMNT] PASS`.
pub fn dev_mount() {
    // 引导根 cpio 已带 dev 目录; 磁盘根由 installer 建 /dev. EEXIST 即复用.
    let mkdir_rc = fs_mkdir(b"/dev\0");
    if mkdir_rc != 0 && mkdir_rc != -EEXIST {
        print("[DEVMNT] FAIL: mkdir /dev rc=");
        print_dec(i64::from(mkdir_rc));
        print_char(b'\n');
        return;
    }
    let mount_rc = fs_mount(b"none\0", b"/dev\0", b"devfs\0", b"defaults\0");
    if mount_rc != 0 {
        print("[DEVMNT] FAIL: mount devfs rc=");
        print_dec(i64::from(mount_rc));
        print_char(b'\n');
        return;
    }
    // 自证: mount 返回 0 只证明挂载表登记成功, 再打开一个标准设备节点证明
    // devfs 实例真的覆盖了 `/dev`, 而不是空挂载点.
    let fd = fs_open(b"/dev/null\0", O_RDONLY, 0);
    if fd < 0 {
        print("[DEVMNT] FAIL: open /dev/null rc=");
        print_dec(i64::from(fd));
        print_char(b'\n');
        return;
    }
    let _ = fs_close(fd);
    println("[DEVMNT] PASS: /dev devfs mounted, /dev/null reachable");
}

/// 在根定下来之后挂载生产 `/proc` (`ProcFS`).
///
/// 与 [`dev_mount`] 同口径：必须在 `switch_root` 之后挂，否则切根后挂载点
/// 留在旧根不可见；只挂一次，重复挂载由 procfs 自身幂等处理。
///
/// PF-5 三态: mkdir/mount/自证任一步失败打印 `[PROCFS] FAIL` 并继续
/// (不 panic)，判据由启动门禁消费 `[PROCFS] PASS`。
pub fn proc_mount() {
    let mkdir_rc = fs_mkdir(b"/proc\0");
    if mkdir_rc != 0 && mkdir_rc != -EEXIST {
        print("[PROCFS] FAIL: mkdir /proc rc=");
        print_dec(i64::from(mkdir_rc));
        print_char(b'\n');
        return;
    }
    let mount_rc = fs_mount(b"none\0", b"/proc\0", b"procfs\0", b"defaults\0");
    if mount_rc != 0 {
        print("[PROCFS] FAIL: mount procfs rc=");
        print_dec(i64::from(mount_rc));
        print_char(b'\n');
        return;
    }
    // 自证: mount 返回 0 只证明挂载表登记成功；再打开 `/proc/version`
    // 证明 ProcFs 实例真的覆盖了 `/proc`，而不是空挂载点。
    let fd = fs_open(b"/proc/version\0", O_RDONLY, 0);
    if fd < 0 {
        print("[PROCFS] FAIL: open /proc/version rc=");
        print_dec(i64::from(fd));
        print_char(b'\n');
        return;
    }
    let _ = fs_close(fd);
    println("[PROCFS] PASS: /proc procfs mounted, /proc/version reachable");
}

/// D5-h: Linux 式 `switch_root` — 把视图根从引导根换成磁盘真实根.
///
/// 拓扑由 D5-e 裁定: 内核恒把 ramfs 挂 "/", EGFS 只挂非根挂载点 "/disk", 并把
/// boot-module cpio 全量安装进去 (`functions/init.rs::install_disk_root`). 本函数
/// 在**所有探针之前** pivot 到 "/disk", 此后用户态路径一律落到磁盘根.
///
/// A-14 同口径三态: 磁盘根未安装 (无盘) 打印 SKIP; 装了盘但 mkdir/pivot/读回失败
/// 打印 FAIL 并继续 —— 不 panic, 后续探针仍在引导根下跑, 失败信号由
/// `scripts/aarch64_egfs_disk_boot_test.sh` 消费.
///
/// SIMPLIFIED: 不 re-exec 新根的 `/init` (Linux `switch_root` 会 exec); 影响面:
/// 本进程映像仍来自引导根, 只有文件访问改走磁盘根; 何时需扩展: 磁盘根 init 与
/// 引导 init 分叉时补 `proc_exec(b"/init\0")`.
pub fn switch_root_probe() {
    if !file_present(b"/disk/init\0") {
        println("[SWROOT] SKIP: no disk root");
        return;
    }
    // put_old 二启时已存在, EEXIST 即复用 (与 Linux switch_root 工具同口径).
    let mkdir_rc = fs_mkdir(b"/disk/oldroot\0");
    if mkdir_rc != 0 && mkdir_rc != -EEXIST {
        print("[SWROOT] FAIL: mkdir /disk/oldroot rc=");
        print_dec(i64::from(mkdir_rc));
        print_char(b'\n');
        return;
    }
    let pivot_rc = env_pivot_root(b"/disk\0", b"/disk/oldroot\0");
    if pivot_rc != 0 {
        print("[SWROOT] FAIL: pivot_root rc=");
        print_dec(i64::from(pivot_rc));
        print_char(b'\n');
        return;
    }
    // 切根后以**视图路径** "/init" 读回: 旧根挂载已被摘除, 该路径只能解析到磁盘根,
    // 故读到字节即证明用户态文件访问真落到 EGFS, 而不是"只改了根前缀".
    let fd = fs_open(b"/init\0", O_RDONLY, 0);
    if fd < 0 {
        print("[SWROOT] FAIL: open /init after pivot rc=");
        print_dec(i64::from(fd));
        print_char(b'\n');
        return;
    }
    let mut buf = [0u8; 64];
    let n = fs_read(fd, &mut buf);
    let _ = fs_close(fd);
    if n <= 0 {
        print("[SWROOT] FAIL: read /init after pivot rc=");
        print_dec(i64::from(n));
        print_char(b'\n');
        return;
    }
    print("[SWROOT] PASS: pivot to /disk, read /init bytes=");
    print_dec(i64::from(n));
    print_char(b'\n');
}

/// 档 B: 把 0/1/2 装成真实终端 fd.
///
/// `/dev/console` 打开时绑定当前 active VT; 之后 stdin 读该 VT 的输入环,
/// stdout/stderr 写 devfs Console (串口 + active VT). 任何一步失败都打印
/// FAIL 并保留原状 (fail-closed, 不伪造一个"看起来能用"的 fd).
pub fn install_stdio() {
    const PROBE_CONSOLE: &[u8] = b"/dev/console\0";
    let fd = fs_open(PROBE_CONSOLE, O_RDWR, 0);
    if fd < 0 {
        print("[STDIO] FAIL: open /dev/console rc=");
        print_dec(i64::from(fd));
        print_char(b'\n');
        return;
    }
    let mut ok = true;
    let mut target = 0;
    while target < 3 {
        ok &= dup2_fd(fd, target) == target;
        target += 1;
    }
    if fd > 2 {
        let _ = fs_close(fd);
    }
    if ok {
        println("[STDIO] PASS: fd 0/1/2 -> /dev/console");
    } else {
        print("[STDIO] FAIL: dup2 rc mismatch, src fd=");
        print_dec(i64::from(fd));
        print_char(b'\n');
    }
}
