#![deny(unsafe_code)]
//! init 启动子系统 — functions 层安全代理
//!
//! @SAFE: 本文件不含 unsafe 代码。
//! 所有 unsafe 操作已委托至 privileged::proc::api。
//!
//! ## 职责
//!
//! - 查询 init 启动状态 (0=未启动, 1=initramfs 解压, 2=加载, 3=Ring 3)
//! - 提供类型安全的常量供其他服务引用
//!
//! ## 启动流程 (由本模块 [`launch_first_user_process`] 编排驱动)
//!
//! 1. 挂载 ramfs 为 `/`
//! 2. 解压 boot-module 交付的 initramfs cpio 到 ramfs
//! 3. 加载 `/init` ELF, 创建 PID 1
//! 4. 加入调度器, 切换 Ring 3

// ============================================================================
// init 启动状态常量
// ============================================================================

/// 未启动
pub const INIT_STATUS_NOT_STARTED: u32 = 0;
/// initramfs 解压中
pub const INIT_STATUS_UNPACKING: u32 = 1;
/// init ELF 加载中
pub const INIT_STATUS_LOADING: u32 = 2;
/// 已 Ring 3 进入 (init 运行中)
pub const INIT_STATUS_RUNNING: u32 = 3;

// ============================================================================
// safe 状态查询 API
// ============================================================================

/// 查询 init 启动状态
#[inline]
#[must_use]
pub fn init_launch_status() -> u32 {
    crate::privileged::proc::init_launch_status()
}

/// init 是否已运行 (>= 3 表示已进入 Ring 3)
#[inline]
#[must_use]
pub fn is_init_running() -> bool {
    init_launch_status() >= INIT_STATUS_RUNNING
}

// ============================================================================
// initramfs 载体装载 (K-07b: 用户态程序经文件系统进入, 双架构共用)
// ============================================================================

// initramfs cpio 不再编译期嵌入 (用户裁定 D3 严格零嵌入): 由引导器作为 boot-module
// 交付内存, 经 `privileged::boot::initrd_blob()` 取用 (见下方 `load_init_from_initramfs`).

/// 把 boot-module 交付的 initramfs 解包到目标根 `target`.
///
/// 返回解压条目数; 无 boot-module 返回 `-1`, 解包失败返回 `-2`. 只负责解包与
/// 日志, 不装载 ELF —— 磁盘根直启与 ramfs 引导根共用同一份引导载体.
fn unpack_boot_initramfs(target: &str) -> Result<usize, i32> {
    let Some(blob) = crate::privileged::boot::initrd_blob() else {
        crate::klog_boot_info!("[USER] no boot-module initrd (cpio must come from bootloader)");
        return Err(-1);
    };
    crate::klog_boot_info!("[USER] initramfs from boot module ({} bytes)", blob.len());
    match crate::functions::fs::initramfs::unpack(blob, target, 0) {
        Ok(count) => {
            crate::klog_boot_info!("[USER] initramfs: {} files unpacked", count);
            Ok(count)
        }
        Err(e) => {
            crate::klog_boot_info!("[USER] initramfs unpack failed: {}", e);
            Err(-2)
        }
    }
}

/// 在既有根文件系统上装载 `init_path`, 失败且不是 `/init` 时回退 `/init` 一次.
///
/// 只读 ELF 前缀, 不负责解包/挂载. 返回 `(pid, 是否回退)`, 失败 `pid <= 0`.
fn load_init_elf_with_fallback(init_path: &str) -> (i32, bool) {
    crate::klog_boot_info!("[USER] init path: {}", init_path);
    crate::privileged::proc::set_init_status(INIT_STATUS_LOADING);

    let mut fell_back = false;
    let mut pid = load_init_elf(init_path);
    if pid <= 0 && init_path != "/init" {
        crate::klog_err!(
            Boot,
            "[USER] rdinit {} failed ({}); falling back to /init",
            init_path,
            pid
        );
        pid = load_init_elf("/init");
        fell_back = pid > 0;
    }
    if pid > 0 {
        // PID 1 没有 execve 参数；仍必须建立带 auxv 的 Linux 初始栈，
        // 否则动态解释器拿不到 AT_PHDR/AT_BASE/AT_ENTRY.
        let _ = crate::privileged::proc::mechanism::user_proc_setup_empty_argv(pid.cast_unsigned());
    }
    (pid, fell_back)
}

/// ramfs 引导根路径: 解压 boot-module initramfs 到 `/` 并装载 `init_path`.
///
/// 用于无盘 memory mode 与安装器/救援介质 (`egfs.memory=1`). 返回
/// `(pid, 是否回退)`, `pid <= 0` 表示载体不可用或 ELF 装载失败.
fn load_init_from_initramfs(init_path: &str) -> (i32, bool) {
    if let Err(code) = unpack_boot_initramfs("/") {
        return (code, false);
    }
    load_init_elf_with_fallback(init_path)
}

/// EGFS 直接根路径: 已安装盘跳过解包, 空盘首次只解包一次到 EGFS 根后装载.
///
/// 幂等判据是根上 `/init` 是否存在: 存在即持久根已安装, 不覆盖用户改动;
/// 不存在则把同一份 cpio 直接解包到 `/` (不再经过 `/disk` 二次挂载/复制),
/// sync 后回读 `/init` 验证写路径真落盘. 返回 `(pid, 是否回退)`.
fn load_init_from_egfs_root(init_path: &str) -> (i32, bool) {
    if crate::functions::fs::api::vfs_stat_safe(c"/init".as_ptr().cast(), 0).is_some() {
        crate::klog_boot_info!("[USER] EGFS root present (skip install)");
    } else {
        let count = match unpack_boot_initramfs("/") {
            Ok(count) => count,
            Err(code) => return (code, false),
        };
        let sync_rc = crate::functions::fs::api::vfs_sync();
        if sync_rc != 0 {
            crate::privileged::klog_warn!(FS, "EGFS root sync failed before readback: {}", sync_rc);
        }
        // 写路径曾静默丢数据 (#345/#348): 只数解压条目证不了字节真落盘, 必须回读.
        let readback = crate::functions::fs::api::read_file_kernel(
            "/init",
            0,
            crate::functions::proc::exec::ELF_MAX_SIZE,
        );
        match readback {
            Some(elf) if !elf.is_empty() => crate::klog_boot_info!(
                "[USER] EGFS root installed: {} files, /init read back {} bytes",
                count,
                elf.len()
            ),
            _ => crate::klog_boot_info!(
                "[USER] EGFS root install incomplete: {} files unpacked, /init unreadable",
                count
            ),
        }
    }
    load_init_elf_with_fallback(init_path)
}

/// 从已解包的根装载一个 ELF 及其 `PT_INTERP`, 返回 pid 或负错误码.
///
/// 调用方须先完成根文件系统挂载与必要的 cpio 解包; 本函数只做只读前缀读取与
/// 双映像装载, 不切用户态.
fn load_init_elf(path: &str) -> i32 {
    let Ok(elf) = crate::functions::proc::elf::read_elf_prefix_kernel(path, 0) else {
        return -3;
    };
    let interp = match crate::privileged::proc::elf::interp_path(&elf) {
        Ok(Some(interp_path)) => {
            let Ok(bytes) = crate::functions::proc::elf::read_elf_prefix_kernel(interp_path, 0)
            else {
                return -4;
            };
            Some(bytes)
        }
        Ok(None) => None,
        // 目标自带畸形 PT_INTERP 时按 ENOEXEC 拒绝启动，不得静态装载后跳进坏入口.
        Err(_) => return -5,
    };
    let (interp_ptr, interp_len) = interp.as_ref().map_or((core::ptr::null(), 0), |bytes| {
        (bytes.as_ptr(), bytes.len() as u64)
    });
    let pid = crate::privileged::proc::mechanism::user_proc_load_elf_from_memory_with_interp(
        elf.as_ptr(),
        elf.len() as u64,
        interp_ptr,
        interp_len,
        0,
    );
    // 装载器建进程时 comm 为空；Linux 首进程的 comm 来自被装载路径的 basename，
    // 在进入用户态前补齐，保证 `/proc/<pid>/status` 的 `Name` 不是空串.
    if pid > 0 {
        let comm = crate::functions::proc::comm::comm_from_path(path.as_bytes());
        let _ = crate::privileged::proc::api::user_proc_set_name(pid.cast_unsigned(), &comm);
    }
    pid
}

// ============================================================================
// boot 启动编排 (阶段 4b: 自 privileged::proc::launch_first_user_process 下沉)
// ============================================================================

/// 启动首个用户进程 (init) — 阶段 4b 自 privileged 下沉的 boot 编排.
///
/// 根选择:
/// - `/` 已被 EGFS 占据 (磁盘正常启动/空盘首启): 不挂 ramfs, 已安装盘直接装载
///   盘上 `init_path`; 空盘仅在根上解包一次 boot-module 后装载.
/// - `/` 未挂载 (无盘 memory mode / `egfs.memory=1` 安装器介质): 挂 ramfs 到 `/`,
///   解包 boot-module, 装载 `init_path`.
///
/// 正常路径下进入用户态不返回; 若机制入口返回, 尾部停机兜底.
pub fn launch_first_user_process() -> ! {
    crate::klog_boot_info!("[USER] Launching init process...");

    crate::privileged::proc::set_init_status(INIT_STATUS_UNPACKING);
    let init_path = crate::privileged::boot::get_boot_info().init_path.as_str();

    let (pid, fell_back) = if crate::functions::fs::api::vfs_is_mount_point_safe("/") {
        crate::klog_boot_info!("[USER] root is EGFS (direct boot), skip ramfs mount");
        load_init_from_egfs_root(init_path)
    } else {
        // 1. 挂载 ramfs 为根文件系统 (无盘 memory mode / 安装器/救援介质)
        let mount_result = crate::functions::fs::vfs_mount_safe("/", "ramfs");
        crate::klog_boot_info!("[USER] ramfs mount result={}", mount_result);
        if mount_result < 0 {
            crate::klog_boot_info!("[USER] Warning: ramfs mount on / failed ({})", mount_result);
        }
        // 2. 解压 boot-module initramfs 并装载 rdinit 选中的 PID 1 (缺省 /init)
        load_init_from_initramfs(init_path)
    };

    #[cfg(target_arch = "x86_64")]
    {
        // 严格零嵌入 (D4): init 只来自引导器 boot-module 或已安装 EGFS 根;
        // 无内嵌 init.bin 回退.
        if pid > 0 {
            crate::privileged::proc::set_init_status(INIT_STATUS_RUNNING);
            let loaded_path = if fell_back { "/init" } else { init_path };
            crate::klog_boot_info!(
                "[USER] Entering Ring 3 (init from {}, pid={})...",
                loaded_path,
                pid
            );
            crate::privileged::proc::mechanism::enter_user_process(pid.cast_unsigned());
        }
        crate::klog_err!(
            Boot,
            "[USER] no boot-module /init (zero-embed; bootloader must supply initramfs)"
        );
        crate::privileged::debug::qemu_exit(false);
    }

    #[cfg(target_arch = "aarch64")]
    {
        // 禁用 IRQ 以防止 timer 中断在 ELF 加载/进程创建期间干扰,
        // 导致非确定性挂起 (PMM 分配/页表操作/调度器状态不一致).
        // SAFETY: 其后 enter_user_process 以 `-> !` 进入 EL0 不再返回本 EL1 上下文;
        // 进入 EL0 的 PSTATE 由 enter_user 写入 SPSR_EL1 (I 位清零 ⇒ EL0 可被抢占),
        // 与本处 EL1 侧的中断屏蔽状态无关, 故无需恢复.
        let _saved = crate::arch!(interrupt_disable());

        if pid > 0 {
            crate::privileged::proc::set_init_status(INIT_STATUS_RUNNING);
            let loaded_path = if fell_back { "/init" } else { init_path };
            crate::klog_boot_info!(
                "[USER] Entering EL0 (init from {}, pid={})...",
                loaded_path,
                pid
            );
            crate::privileged::proc::mechanism::enter_user_process(pid.cast_unsigned());
        }
        crate::klog_err!(
            Boot,
            "[USER] no boot-module /init (zero-embed; bootloader must supply initramfs)"
        );
    }

    // x86_64 分支以 qemu_exit(`-> !`) 收尾; aarch64 分支落此 halt 循环.
    #[cfg(target_arch = "aarch64")]
    loop {
        crate::arch!(halt());
    }
}

// ============================================================================
// 单元测试 (host)
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_init_status_not_running_when_zero() {
        // 启动前状态应为 0
        // 注: host 进程下 status 可能为 0, 验证语义
        assert!(!is_init_running() || init_launch_status() == 0);
    }

    #[test]
    fn test_init_status_constants_distinct() {
        assert_ne!(INIT_STATUS_NOT_STARTED, INIT_STATUS_UNPACKING);
        assert_ne!(INIT_STATUS_UNPACKING, INIT_STATUS_LOADING);
        assert_ne!(INIT_STATUS_LOADING, INIT_STATUS_RUNNING);
    }
}
