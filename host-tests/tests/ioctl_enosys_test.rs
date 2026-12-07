//! `sys_ioctl` 行为契约测试 (P1-I-39)
//!
//! 验证:
//! 1. TCGETS stub 必须返回 -ENOSYS 而非假装成功
//! 2. 未知 ioctl 命令返回 -ENOTTY
//! 3. arg=0 返回 -EINVAL
//! 4. TIOCGWINSZ 无终端时返回 -ENOTTY (几何取自绑定 VT, 不再填 80x25 假值)
//!
//! ## B08-20 迁移 (2026-09-06)
//! 删除本地 `sys_ioctl_contract` / `Winsize` / 错误码常量平行镜像, 改引内核
//! 真实源码 `edgine::kernel::functions::fs::file_ops::ioctl_syscall` (functions 层,
//! 100% safe, pub fn, host 可直接调用).
//! - TIOCGWINSZ 命令常量 (0x5413) / TCGETS (0x5401) 为内核私有常量, 测试侧
//!   保留镜像并标注同步 (参考 `lib_string_strlen_safe` 的 `STRLEN_MAX` 做法).
//! - 错误码不再硬编码, 统一经 `Errno::as_ret()` 引用内核 errno 编码.
//! - 用户指针校验 (`USER_ADDR_MAX`) 是内核真实行为: host 用堆 (Box) 分配的
//!   Winsize 缓冲区地址 < `USER_ADDR_MAX` 可通过校验; 栈地址会因超界返回 EFAULT.

use edgine::kernel::functions::fs::file_ops::ioctl_syscall;
use edgine::kernel::privileged::syscall::Errno;

/// 内核私有命令常量镜像 (`functions/fs/file_ops.rs`, 非 pub)
/// 与内核 `const TIOCGWINSZ: u64 = 0x5413` 同步; 若内核改值需同步.
const TIOCGWINSZ: u64 = 0x5413;
/// 内核私有命令常量镜像 (`functions/fs/file_ops.rs`)
const TCGETS: u64 = 0x5401;
/// 未知命令 (验证回退 ENOTTY)
const TIOCSETAF: u64 = 0x5404;
/// 未知命令 (验证回退 ENOTTY)
const FIONREAD: u64 = 0x541B;

/// 与内核 `ioctl_syscall` TIOCGWINSZ 分支相同的 `Winsize` 布局 (repr(C))
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Winsize {
    row: u16,
    col: u16,
    xpixel: u16,
    ypixel: u16,
}

#[test]
fn tcgets_stub_returns_enosys_not_zero() {
    // P1-I-39 验收: TCGETS 必须返回 ENOSYS, 不能假装成功
    let mut ws = Box::new(Winsize::default());
    let arg = &raw mut *ws as u64;
    let ret = ioctl_syscall(1, TCGETS, arg);
    assert_eq!(
        ret,
        Errno::Enosys.as_ret(),
        "P1-I-39: TCGETS stub 必须返回 -ENOSYS, 实际 = {ret}"
    );
    // termios 缓冲区不被填充, 也不被破坏 (内核端 stub 路径无副作用)
    assert_eq!(ws.row, 0, "P1-I-39: ENOSYS 路径不应修改 termios 缓冲区");
}

#[test]
fn tcgets_returns_enosys_for_any_fd() {
    // P1-I-39 验收: 任意 fd 调用 TCGETS 返回 ENOSYS
    for fd in [0i32, 1, 2, 100, -1] {
        let ws = Box::new(Winsize::default());
        let ret = ioctl_syscall(fd, TCGETS, &raw const *ws as u64);
        assert_eq!(
            ret,
            Errno::Enosys.as_ret(),
            "P1-I-39: fd={fd} 调用 TCGETS 必须返回 -ENOSYS"
        );
    }
}

#[test]
fn unknown_ioctl_returns_enotty() {
    // 未知命令必须返回 ENOTTY (POSIX 约定)
    let ws = Box::new(Winsize::default());
    let arg = &raw const *ws as u64;
    let ret = ioctl_syscall(0, FIONREAD, arg);
    assert_eq!(
        ret,
        Errno::Enotty.as_ret(),
        "P1-I-39: 未知 ioctl 必须返回 -ENOTTY"
    );
    let ret = ioctl_syscall(0, TIOCSETAF, arg);
    assert_eq!(
        ret,
        Errno::Enotty.as_ret(),
        "P1-I-39: 未知 ioctl 必须返回 -ENOTTY"
    );
}

#[test]
fn arg_zero_returns_einval() {
    // arg=0 是无效指针, 必须返回 EINVAL
    let ret = ioctl_syscall(0, TIOCGWINSZ, 0);
    assert_eq!(
        ret,
        Errno::Einval.as_ret(),
        "P1-I-39: arg=0 必须返回 -EINVAL"
    );
}

#[test]
fn vt_activate_requires_open_tty_fd() {
    // VT_ACTIVATE 是 tty 专属命令: host 侧没有 fd 表, 任意 fd 都必须
    // 在触碰 VT 表之前返回 EBADF, 不能凭整数 fd 切屏.
    let ret = ioctl_syscall(0, 0x5606, 2);
    assert_eq!(
        ret,
        Errno::Ebadf.as_ret(),
        "VT_ACTIVATE 在无打开的 tty fd 时必须返回 -EBADF, 实际 = {ret}"
    );
}

#[test]
fn tiocgwinsz_without_terminal_returns_enotty() {
    // TIOCGWINSZ 的几何现在取自**该终端绑定的 VT** (2026-12-07: 原先固定返回
    // 80x25 假值). host 侧没有装 VT 控制台, 也不存在 tty 绑定 ⇒ 必须 ENOTTY,
    // 不能返回假尺寸让程序按错误宽度排版. 真尺寸由 QEMU 腿 `[VT-GEO]` 断言.
    let mut ws = Box::new(Winsize::default());
    let ret = ioctl_syscall(1, TIOCGWINSZ, &raw mut *ws as u64);
    assert_eq!(
        ret,
        Errno::Enotty.as_ret(),
        "P1-I-39: 无终端时必须返回 -ENOTTY (不得填假 80x25)"
    );
}

#[test]
fn tiocgwinsz_user_ptr_oob_returns_efault() {
    // 内核真实行为: 用户指针校验 (USER_ADDR_MAX = 0x0000_7FFF_FFFF_F000) 是
    // 框架层强制的. 内核空间地址 (> USER_ADDR_MAX) 会被判为非法用户指针 →
    // write_struct_to_user 返回 false → ioctl_syscall 返回 EFAULT.
    // 此断言固化内核用户指针代理边界 (I4). 注: host 栈/堆地址可能落在
    // USER_ADDR_MAX 内 (返回 0), 故使用确定性的内核空间地址.
    let kernel_addr: u64 = 0xFFFF_8000_DEAD_BEEF; // > USER_ADDR_MAX
    let ret = ioctl_syscall(1, TIOCGWINSZ, kernel_addr);
    assert_eq!(
        ret,
        Errno::Efault.as_ret(),
        "P1-I-39: 超 USER_ADDR_MAX 的用户指针必须返回 -EFAULT"
    );
}

#[test]
fn isatty_simulation_via_ioctl_return_code() {
    // P1-I-39 验收: isatty() 在非 tty fd 上正确返回 0 (不假设是终端).
    // isatty() = (ioctl(TCGETS) == 0); 修复后 TCGETS 返回 ENOSYS, 故 isatty() 正确返回 0.
    let ws = Box::new(Winsize::default());
    let fd = 99; // 非 tty fd
    let rc = ioctl_syscall(fd, TCGETS, &raw const *ws as u64);
    let isatty_result = i32::from(rc == 0);
    assert_eq!(
        isatty_result, 0,
        "P1-I-39: ioctl 失败时 isatty() 必须返回 0 (非终端)"
    );
}
