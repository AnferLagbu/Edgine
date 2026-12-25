#![deny(unsafe_code)]
//! clone — functions 层安全代理
//!
//! 为 clone 系统调用提供参数验证:
//! - flags 合法性检查
//! - `child_stack` 对齐检查
//! - `CLONE_VM` + `CLONE_THREAD` 必须同时设置 `CLONE_SIGHAND`
//! - `CLONE_THREAD` 必须同时设置 `CLONE_VM`
//!
//! ## 安全边界
//!
//! - functions 层验证标量参数和标志组合
//! - 页表/进程操作委托给 privileged 层 (TCB)

use crate::functions::config::memory::USER_KSTACK_SIZE;
use crate::privileged::proc::api;
use crate::privileged::proc::{ForkChild, Process, ProcessState};
use crate::privileged::syscall::Errno;
use core::sync::atomic::Ordering;

// clone 标志位 — 单一权威源 `edgine_abi::thread`, 经 `functions::syscall::types`
// 的 glob re-export 消费 (与调度属性 ABI 同口径). 仅引入本模块实际使用项.
use crate::functions::syscall::types::{
    CLONE_CHILD_CLEARTID, CLONE_CHILD_SETTID, CLONE_FILES, CLONE_FS, CLONE_PARENT_SETTID,
    CLONE_SIGHAND, CLONE_THREAD, CLONE_VM,
};

/// clone3 扩展字段整理后的内核参数（`set_tid` / `cgroup`）.
///
/// `requested_pid == 0` 表示自动分配 PID；`cgroup_id == 0` 表示不迁移 cgroup。
#[derive(Copy, Clone, Default)]
pub struct CloneExtras {
    /// clone3 `set_tid` 指定的 PID（仅支持根 PID namespace，size=1）.
    pub requested_pid: u32,
    /// clone3 `cgroup` 指定的 Edgine cgroup id（配合 `CLONE_INTO_CGROUP`）.
    pub cgroup_id: u64,
}

/// clone3 的栈字段换算：`stack` 是栈底、`stack_size` 是大小，clone(2) 需要初始 RSP。
///
/// `stack_size == 0` 时保持 clone(2) 的“stack 即 RSP”口径；非零时返回栈顶。
///
/// # Errors
///
/// - `stack == 0 && stack_size != 0` → `EINVAL`（有栈大小但无栈底）
/// - `stack + stack_size` 溢出 → `EINVAL`（避免把回绕地址交给子线程）
pub fn clone3_stack_top(stack: u64, stack_size: u64) -> Result<u64, Errno> {
    if stack == 0 {
        return if stack_size == 0 {
            Ok(0)
        } else {
            Err(Errno::Einval)
        };
    }
    if stack_size == 0 {
        return Ok(stack);
    }
    stack.checked_add(stack_size).ok_or(Errno::Einval)
}

/// clone 安全代理
///
/// 验证: flags 合法, `CLONE_VM+CLONE_THREAD` 需要 `CLONE_SIGHAND`,
/// `CLONE_THREAD` 需要 `CLONE_VM`
///
/// # Errors
///
/// - `CLONE_VM`/`CLONE_THREAD` 未同时设置 `CLONE_SIGHAND`, `CLONE_THREAD`
///   未同时设置 `CLONE_VM`, 或 `child_stack` 非零但未按 8 字节对齐 → `EINVAL`
/// - `exit_signal` 超出 `0..=64`（Linux `_NSIG`）→ `EINVAL`
/// - 底层 clone 返回负值时转换为对应的 `Errno`
///
/// `exit_signal` 是 `clone(2)` flags 低字节或 `clone3` 的独立字段；线程组路径
/// 固定不向父组发信号（Linux 语义），普通子进程在最后成员退出时投递一次。
pub fn clone_syscall(
    flags: u64,
    child_stack: u64,
    parent_tidptr: u64,
    child_tidptr: u64,
    tls: u64,
    exit_signal: u64,
) -> Result<usize, Errno> {
    clone_with_extras(
        flags,
        child_stack,
        parent_tidptr,
        child_tidptr,
        tls,
        exit_signal,
        CloneExtras::default(),
    )
}

/// clone3 安全代理：在 legacy clone 参数基础上携带 `set_tid` / `cgroup` 扩展字段.
///
/// # Errors
///
/// 与 [`clone_syscall`] 相同；另在 `requested_pid` 越界时返回 `EINVAL`，
/// 目标 cgroup 不存在时返回 `ENOENT`。
pub fn clone3_syscall(
    flags: u64,
    child_stack: u64,
    parent_tidptr: u64,
    child_tidptr: u64,
    tls: u64,
    exit_signal: u64,
    extras: CloneExtras,
) -> Result<usize, Errno> {
    clone_with_extras(
        flags,
        child_stack,
        parent_tidptr,
        child_tidptr,
        tls,
        exit_signal,
        extras,
    )
}

fn clone_with_extras(
    flags: u64,
    child_stack: u64,
    parent_tidptr: u64,
    child_tidptr: u64,
    tls: u64,
    exit_signal: u64,
    extras: CloneExtras,
) -> Result<usize, Errno> {
    // CLONE_VM + CLONE_THREAD 必须同时设置 CLONE_SIGHAND (POSIX 线程要求)
    // 注: Rust 中 `&` 优先级高于 `==`, 括号仅为明确语义 (B05-31 审计复核).
    if ((flags & CLONE_VM) != 0 || (flags & CLONE_THREAD) != 0) && (flags & CLONE_SIGHAND) == 0 {
        return Err(Errno::Einval);
    }

    // CLONE_THREAD 必须同时共享地址空间 (Linux: SIGHAND 又要求 VM 同时置位).
    // 缺 VM 时无法表达同一地址空间内的线程, 按非法组合拒绝而非静默走 fork 路径.
    if (flags & CLONE_THREAD) != 0 && (flags & CLONE_VM) == 0 {
        return Err(Errno::Einval);
    }

    // 共享信号动作表以共享地址空间为前提 (Linux: SIGHAND ⇒ VM).
    if (flags & CLONE_SIGHAND) != 0 && (flags & CLONE_VM) == 0 {
        return Err(Errno::Einval);
    }

    // SIMPLIFIED: CLONE_FILES 仅接受线程 (CLONE_THREAD).
    // 影响面: 非线程 clone 无法共享 fd 表 (Linux 允许); CLONE_FS 已放开 ——
    // exec 无论是否共享都先拆出私有 FS 副本 (unshare), 独立共享者不受影响.
    // 何时需扩展: 实装 fd 表 unshare (exec 前复制私有句柄表) 后再放开 CLONE_FILES;
    // 在此之前非线程共享 fd 表会让 exec 的 CLOEXEC 关闭波及共享者.
    if (flags & CLONE_FILES) != 0 && (flags & CLONE_THREAD) == 0 {
        return Err(Errno::Einval);
    }

    // SIMPLIFIED: fork 路径 (无 CLONE_VM) 不接受 CLONE_FS —— 子进程 fork 后即可
    // 在别核运行, 事后改写其 FS 上下文的 Arc 与并发 chdir 存在竞态;
    // CLONE_VM 路径的共享在子进程入队前一次闭合.
    if (flags & CLONE_FS) != 0 && (flags & CLONE_VM) == 0 {
        return Err(Errno::Einval);
    }

    // child_stack 如果非零, 必须对齐到 8 字节 (x86_64 SysV ABI 函数入口
    // RSP 为 8 mod 16; musl 的 clone trampoline 会先 and -16 再 sub 8).
    // 若这里强制 16 字节, 真实 musl pthread_create 会被误判 EINVAL 并折叠成
    // EAGAIN, 表现为所有 musl 线程创建失败.
    if !child_stack_is_aligned(child_stack) {
        return Err(Errno::Einval);
    }

    // 线程组不向父组投递退出信号；普通进程的 exit_signal 必须是有效信号号。
    // Linux `_NSIG == 64`，故 64（SIGRTMAX）合法；仅 65 及以上拒绝。
    if exit_signal > 64 {
        return Err(Errno::Einval);
    }
    let exit_signal = if flags & CLONE_THREAD != 0 {
        0
    } else {
        exit_signal
    };

    if extras.requested_pid != 0
        && extras.requested_pid as usize >= crate::privileged::config::MAX_PROCESSES
    {
        return Err(Errno::Einval);
    }
    if extras.cgroup_id != 0
        && (!crate::functions::proc::cgroup::cgroup_is_initialized()
            || crate::functions::proc::cgroup::cgroup_subsystem()
                .find(extras.cgroup_id)
                .is_none())
    {
        return Err(Errno::Enoent);
    }

    // P-09.1: 新进程（非线程）创建前检查 `RLIMIT_NPROC`。线程不重复计入
    // 进程数，沿用本案简化口径；进程表满仍由 clone_impl 的 ENOMEM 兜底。
    if flags & CLONE_THREAD == 0 {
        let process_count = api::proc_used_count();
        if crate::privileged::proc::rlimit::check_nproc_exceeded(process_count) {
            return Err(Errno::Eagain);
        }
    }

    let ret = clone_impl(
        flags,
        child_stack,
        parent_tidptr,
        child_tidptr,
        tls,
        exit_signal,
        extras,
    );
    if ret < 0 {
        Err(Errno::from_ret(ret))
    } else {
        Ok(crate::functions::intcast::usize_from_i64(ret))
    }
}

/// clone 实现 (0 unsafe) — 页表/进程表/用户内存写入全部经 privileged safe API.
///
/// 自 `privileged/syscall/clone.rs` 下沉; 原三处 `unsafe` 用户态 TID 写入改用
/// `privileged::syscall::api::write_struct_to_user` (I4: 用户内存经 privileged 安全代理).
///
/// `flags`: 克隆标志 (`CLONE_VM` | ...)
/// `child_stack`: 子进程的用户栈地址 (0 = 与父进程相同)
/// `parent_tidptr`: 父进程 TID 指针
/// `child_tidptr`: 子进程 TID 指针
/// `tls`: TLS 地址
///
/// 成功返回子进程 PID, 失败返回负 `Errno`.
/// 子进程 TID 写回指针对.
#[derive(Copy, Clone, Default)]
struct TidPtrs {
    parent: u64,
    child: u64,
}

impl TidPtrs {
    fn new(parent: u64, child: u64) -> Self {
        Self { parent, child }
    }
}

fn clone_impl(
    flags: u64,
    child_stack: u64,
    parent_tidptr: u64,
    child_tidptr: u64,
    tls: u64,
    exit_signal: u64,
    extras: CloneExtras,
) -> i64 {
    let parent_pid = match api::process_get_current_pid() {
        0 => return Errno::Echild.as_ret(),
        p => p,
    };

    // 如果没有 CLONE_VM, 行为等同于 fork
    if flags & CLONE_VM == 0 {
        return clone_fork_path(
            flags,
            child_stack,
            TidPtrs::new(parent_tidptr, child_tidptr),
            exit_signal,
            extras,
        );
    }

    // CLONE_VM: 共享地址空间 (创建线程)
    clone_vm_path(
        flags,
        child_stack,
        TidPtrs::new(parent_tidptr, child_tidptr),
        tls,
        exit_signal,
        parent_pid,
        extras,
    )
}

/// fork 路径 (`flags & CLONE_VM == 0`): 复制地址空间 (COW) 并处理 TID 标志
fn clone_fork_path(
    flags: u64,
    child_stack: u64,
    tids: TidPtrs,
    exit_signal: u64,
    extras: CloneExtras,
) -> i64 {
    let parent_tidptr = tids.parent;
    let child_tidptr = tids.child;
    let child_pid =
        api::sys_fork_with_exit_signal_ex(exit_signal, extras.requested_pid, extras.cgroup_id);
    if child_pid == 0 {
        return if extras.requested_pid != 0 {
            Errno::Eagain.as_ret()
        } else {
            Errno::Enomem.as_ret()
        };
    }

    // 如果指定了 child_stack, 修改子进程的 RSP
    if child_stack != 0 {
        let _ = api::process_with_mut(child_pid, |p| {
            p.with_context_mut(|ctx| ctx.rsp = child_stack);
        });
    }

    // CLONE_PARENT_SETTID: 写 TID 到 parent_tidptr
    if flags & CLONE_PARENT_SETTID != 0 && parent_tidptr != 0 {
        let tid: i32 = child_pid.cast_signed();
        // 忽略理由：子进程已创建，parent_tid 写失败不撤销 clone（Linux 同语义），
        // 用户仍拿到 child pid，后续可通过 wait 回收。
        let _ = crate::privileged::syscall::api::write_struct_to_user(parent_tidptr, &tid);
    }

    // CLONE_CHILD_CLEARTID: 登记清除地址, 退出时写 0 并 futex 唤醒.
    // fork 路径不处理 CLONE_CHILD_SETTID (父上下文写入会落在父地址空间,
    // 子进程 COW 后不可见; Linux 同样仅在子上下文/共享地址空间写).
    if flags & CLONE_CHILD_CLEARTID != 0 && child_tidptr != 0 {
        // 忽略理由：子进程可能在登记前已退出；clear_child_tid 仅影响退出时清零，
        // 进程不存在时无地址可清，不影响 clone 返回的 pid。
        let _ = api::process_with_mut(child_pid, |p| {
            p.clear_child_tid
                .store(child_tidptr, core::sync::atomic::Ordering::Release);
        });
    }

    // D1: CLONE_NEW* — 为子进程创建新 namespace
    let new_ns_flags = flags & crate::privileged::proc::namespace::CLONE_NEW_ALL;
    if new_ns_flags != 0 {
        let mount_pair = api::process_with_mut(child_pid, |p| {
            let (old_mount_id, parent_ns) = {
                // 子进程已通过 fork 继承了父进程的 namespace
                // 现在根据 CLONE_NEW* 创建新实例
                let current_ns = p.namespaces.lock();
                (
                    current_ns.mount.id,
                    crate::privileged::proc::NamespaceSet::clone_from(&current_ns, new_ns_flags),
                )
            };
            let new_mount_id = parent_ns.mount.id;
            *p.namespaces.lock() = parent_ns;
            (old_mount_id, new_mount_id)
        });
        // VFS 挂载表在进程表锁外克隆: 子表复制父表当前全部挂载点.
        if let Some((parent_mount_id, child_mount_id)) = mount_pair
            && parent_mount_id != child_mount_id
        {
            crate::functions::fs::vfs_manager::VFS_MANAGER
                .clone_mount_namespace(parent_mount_id, child_mount_id);
        }
    }

    i64::from(child_pid)
}

/// `CLONE_VM` 路径 (创建线程): 分配 PCB → 继承属性/内核栈/上下文 → 注册调度
fn clone_vm_path(
    flags: u64,
    child_stack: u64,
    tids: TidPtrs,
    tls: u64,
    exit_signal: u64,
    parent_pid: u32,
    extras: CloneExtras,
) -> i64 {
    let parent_cr3 = api::process_with(parent_pid, |p| p.cr3.load(Ordering::SeqCst)).unwrap_or(0);
    if parent_cr3 == 0 {
        return Errno::Enomem.as_ret();
    }

    // K-02: CLONE_THREAD 走"入组"语义; 仅 CLONE_VM 仍是共享地址空间的独立进程.
    let joins_group = flags & CLONE_THREAD != 0;

    // 分配子进程 PID（clone3 set_tid 指定时精确占用）
    let child_pid = if extras.requested_pid != 0 {
        api::proc_alloc_pid_at(extras.requested_pid)
    } else {
        api::proc_alloc_pid()
    };
    if child_pid == 0 {
        return if extras.requested_pid != 0 {
            Errno::Eagain.as_ret()
        } else {
            Errno::Enomem.as_ret()
        };
    }

    // 登记前的任何失败都必须归还 PID 位图槽位: PCB 由各回滚分支自行释放,
    // 但 `Process::drop` 不碰位图 (只有 `remove_and_free` 才释放), 漏还即永久
    // 占用一个 PID (与 `sys_fork` 失败路径同口径).
    let Some(mut child) = vm_child_alloc(parent_pid, child_pid, parent_cr3, joins_group) else {
        api::proc_free_pid(child_pid);
        return Errno::Enomem.as_ret();
    };

    // 继承父进程属性 / 内核栈 / 上下文 (失败时句柄 Drop 回滚 PCB)
    if let Err(ret) = vm_child_inherit(
        parent_pid,
        &mut child,
        parent_cr3,
        child_stack,
        tls,
        exit_signal,
    ) {
        api::proc_free_pid(child_pid);
        return ret;
    }

    let cgroup_attached = if extras.cgroup_id != 0 {
        if let Err(errno) = attach_child_cgroup(child_pid, extras.cgroup_id) {
            api::proc_free_pid(child_pid);
            return errno.as_ret();
        }
        child.with_process_mut(|child| {
            child.cgroup_id.store(extras.cgroup_id, Ordering::Release);
        });
        true
    } else {
        false
    };

    if let Err(ret) = vm_child_register(flags, &mut child, child_pid, parent_pid, tids, joins_group)
    {
        // `vm_child_register` 的失败分支都在进程表登记之前 (含 TID 回写失败),
        // PID 仍归本路径持有; 句柄 Drop 释放半成品 PCB.
        if cgroup_attached {
            detach_child_cgroup(child_pid);
        }
        api::proc_free_pid(child_pid);
        return ret;
    }

    i64::from(child_pid)
}

/// 把尚未登记的新线程/子进程挂到目标 cgroup；失败返回 `ENOENT`/`EAGAIN`.
fn attach_child_cgroup(pid: u32, cgroup_id: u64) -> Result<(), Errno> {
    if !crate::functions::proc::cgroup::cgroup_is_initialized()
        || crate::functions::proc::cgroup::cgroup_subsystem()
            .find(cgroup_id)
            .is_none()
    {
        return Err(Errno::Enoent);
    }
    crate::functions::proc::cgroup::cgroup_subsystem()
        .migrate(pid, cgroup_id)
        .map_err(|_| Errno::Eagain)
}

/// 撤销 clone 失败子进程已登记的 cgroup 成员身份.
fn detach_child_cgroup(pid: u32) {
    if !crate::functions::proc::cgroup::cgroup_is_initialized() {
        return;
    }
    if let Some(group) = crate::functions::proc::cgroup::cgroup_subsystem().cgroup_of(pid) {
        group.detach_proc(pid);
    }
}

/// 分配子进程 PCB 并登记父进程 cr3 持有者; 失败返回 `None` (PCB 已回滚)
///
/// `joins_group` 为真时子 TCB 是父线程同组的线程: 其新组不登记父组 (线程不进入
/// 任何 `children` 列表, 父子关系归线程组, 见 K-04/K-06).
fn vm_child_alloc(
    parent_pid: u32,
    child_pid: u32,
    parent_cr3: u64,
    joins_group: bool,
) -> Option<ForkChild> {
    // 克隆父进程名称
    let name_str = api::process_with(parent_pid, |p| {
        let name = p.name.lock();
        alloc::string::String::clone(&*name)
    })
    .unwrap_or_default();

    // 创建子进程 (共享 CR3, 不 COW)
    // K-04: 父进程关系落在线程组上; 独立进程组挂到父线程组 tgid 名下.
    let parent_record = if joins_group {
        None
    } else {
        Some(crate::privileged::proc::ProcessId(
            api::process_with(parent_pid, Process::tgid).unwrap_or(parent_pid),
        ))
    };
    // 共享地址空间: 子进程使用父进程的 CR3, 并由 privileged 侧登记持有计数.
    // G1 修复: 父子各持同一个 PML4 物理地址 ⇒ 两者的 Process::drop 都会释放
    // 同一张页表; 无持有计数时先退出者会把另一方仍在使用的页表销毁 (UAF).
    // 登记失败时 ForkChild::allocate 内部已回滚并释放 PCB.
    ForkChild::allocate(child_pid, name_str.as_str(), parent_record, parent_cr3)
}

/// 继承父进程属性、复制内核栈并初始化子进程上下文
///
/// 返回 `Err(ret)` 时 `ret` 即 `clone_impl` 的返回值 (语义与拆分前一致);
/// 失败路径释放半成品 PCB (含共享 cr3 引用).
fn vm_child_inherit(
    parent_pid: u32,
    child: &mut ForkChild,
    parent_cr3: u64,
    child_stack: u64,
    tls: u64,
    exit_signal: u64,
) -> Result<(), i64> {
    // 复制父进程属性
    let (parent_pwm, parent_sched_policy, parent_rt_priority, parent_tls_base) =
        api::process_with(parent_pid, |p| {
            (
                p.pwm.load(Ordering::SeqCst),
                p.sched_policy.load(Ordering::SeqCst),
                p.rt_priority.load(Ordering::SeqCst),
                p.tls_base.load(Ordering::Acquire),
            )
        })
        .unwrap_or((0, 0, 0, 0));
    child.with_process_mut(|child| {
        child.pwm.store(parent_pwm, Ordering::SeqCst);
        child
            .sched_policy
            .store(parent_sched_policy, Ordering::SeqCst);
        child
            .rt_priority
            .store(parent_rt_priority, Ordering::SeqCst);
        // 未指定 CLONE_SETTLS 时子线程继承父线程的 TLS 基址 (Linux 语义)
        child.tls_base.store(parent_tls_base, Ordering::Release);
        // CLONE_VM: 子线程与父线程共享同一地址空间描述符 (VMA 查询单一真源,
        // 指向与 cr3 共享同一地址空间). M5: 继承走 privileged 层安全入口,
        // 由它在子进程侧登记一份持有引用 (与 cr3 帧计数分层). 父进程不在表时
        // 保持未挂载同态 (与原 `if let Some` 语义一致).
        let _ = child.inherit_mm_from(parent_pid);
        child.exit_signal.store(
            crate::privileged::glue::low_u32_from_u64(exit_signal),
            Ordering::Release,
        );
    });

    // 分配内核栈 (用户 TCB 统一 USER_KSTACK_SIZE, 与 fork 路径和释放口径同源).
    // 失败时调用方句柄 Drop 释放半成品 PCB.
    if !child.with_process_mut(|child| child.allocate_user_kernel_stack()) {
        return Err(Errno::Enomem.as_ret());
    }

    // 复制父进程的内核栈
    vm_child_copy_kstack(parent_pid, child);

    // 上下文初始化 (分架构: x86_64 的 cr3/rax/rsp 与 aarch64 的 x29/x25/x27 复用
    // 同一偏移, 见 `arch/aarch64/context.rs` 头注释, 故必须按架构分别写)
    let Some(parent_ctx) = api::process_with(parent_pid, Process::context_snapshot) else {
        crate::slog_err!(Kernel, "clone: 父进程 {} 在进程表中未找到", parent_pid);
        return Err(Errno::Esrch.as_ret());
    };
    vm_child_init_context(child, &parent_ctx, parent_cr3, child_stack, tls);

    Ok(())
}

/// 复制父进程内核栈并重写栈底 canary
fn vm_child_copy_kstack(parent_pid: u32, child: &mut ForkChild) {
    let parent_kstack =
        api::process_with(parent_pid, |p| p.kernel_stack.load(Ordering::SeqCst)).unwrap_or(0);
    let stack_size = crate::privileged::glue::usize_from_u64(USER_KSTACK_SIZE);
    // 源/目标都从"顶部向下 size"起算: 栈顶上方不属于本栈, 正向拷贝会越界读写.
    child.copy_kernel_stack_from(parent_kstack, stack_size);
}

/// 初始化子进程上下文 (共享 CR3, 子进程返回 0) 并设置 TLS 基址
fn vm_child_init_context(
    child: &mut ForkChild,
    parent_ctx: &crate::privileged::proc::ProcessContext,
    parent_cr3: u64,
    child_stack: u64,
    tls: u64,
) {
    child.with_process_mut(|child| {
        child.with_context_mut(|child_ctx| {
            *child_ctx = *parent_ctx;
            // aarch64 的页表根随上下文整体复制 (TTBR0 在 `*child_ctx = *parent_ctx` 中继承),
            // 故该共享 CR3 入参仅在 x86_64 的显式 CR3 写入路径使用
            #[cfg(not(target_arch = "x86_64"))]
            let _ = parent_cr3;
            #[cfg(target_arch = "x86_64")]
            {
                child_ctx.cr3 = parent_cr3; // 共享 CR3
                child_ctx.rax = 0; // 子进程返回 0
                // 如果指定了 child_stack, 修改 RSP
                if child_stack != 0 {
                    child_ctx.rsp = child_stack;
                }
            }
            #[cfg(target_arch = "aarch64")]
            {
                // KPTI-17: 子线程 x0 = 0 (clone 返回值); 用户栈指针在 @128 (SP_EL0).
                child_ctx.extra_regs[0] = 0;
                if child_stack != 0 {
                    child_ctx.ss = child_stack;
                }
                // SP_EL1 (@96) 必须是子线程**自己的**内核栈顶: 沿用父线程的值会
                // 让子线程首次陷入 EL1 时把异常帧压进父线程的栈页.
                child_ctx.ds = child.kernel_stack.load(Ordering::SeqCst) & !0xF;
                // `fpu_pad`(@136, EL0 的 TTBR0) 与 `es`(@104, EL1 视图根) 随 ctx
                // 复制而来: 本路径恒共享父线程页表 (上文 cr3 = parent_cr3), 二者
                // 对父子线程同值, 无需改写.
            }
        });

        // CLONE_SETTLS: 子线程显式指定的 TLS 基址覆盖上面继承自父线程的值.
        // 切换恢复已实装: x86_64 由 process_switch_asm 在装载 fs 段后写
        // IA32_FS_BASE, aarch64 由 context_switch 写 TPIDR_EL0, 取值即本字段.
        if tls != 0 {
            child
                .tls_base
                .store(tls, core::sync::atomic::Ordering::Release);
        }
    });
}

/// 注册子进程到进程表、写回 TID 指针并加入就绪队列
///
/// `joins_group` 为真时先加入父线程所在的线程组, 再登记进程表 —— 写入顺序保证
/// `getpid` 自首次上核起即读到正确的 tgid. 任一步失败都回滚 PCB 与组成员身份
/// (同时释放共享 cr3 引用), 不在进程表中留下半成品. 非入组的 `CLONE_VM` 子进程
/// 在登记成功后进入父线程组的 `children`, 成为可被 wait 收割的独立进程.
fn vm_child_register(
    flags: u64,
    child: &mut ForkChild,
    child_pid: u32,
    parent_pid: u32,
    tids: TidPtrs,
    joins_group: bool,
) -> Result<(), i64> {
    let parent_tidptr = tids.parent;
    let child_tidptr = tids.child;
    // TID 回写放在登记/入组之前: 失败时子 TCB 尚未进进程表、未入组,
    // 调用方归还 PID、句柄 Drop 释放 PCB; 不会留下“TID 没写进去却已登记”的
    // 半成品线程.
    //
    // 写路径经 `write_struct_to_user` 的逐页可写预检: 用户传只读/未映射指针返回
    // `false`, 这里转成 `EFAULT` 而不是静默忽略(UEFI `CR0.WP=1` 下裸 store 会核态
    // #PF 停机).
    if flags & CLONE_PARENT_SETTID != 0 && parent_tidptr != 0 {
        let tid: i32 = child_pid.cast_signed();
        if !crate::privileged::syscall::api::write_struct_to_user(parent_tidptr, &tid) {
            return Err(Errno::Efault.as_ret());
        }
    }

    if flags & CLONE_CHILD_SETTID != 0 && child_tidptr != 0 {
        let tid: i32 = child_pid.cast_signed();
        if !crate::privileged::syscall::api::write_struct_to_user(child_tidptr, &tid) {
            return Err(Errno::Efault.as_ret());
        }
    }

    if flags & CLONE_CHILD_CLEARTID != 0 && child_tidptr != 0 {
        child.with_process_mut(|child| {
            child
                .clear_child_tid
                .store(child_tidptr, core::sync::atomic::Ordering::Release);
        });
    }

    if joins_group {
        let Some(group) = api::process_with(parent_pid, |p| alloc::sync::Arc::clone(p.group()))
        else {
            return Err(Errno::Esrch.as_ret());
        };
        // 组正在 exec de_thread 或已发起组退出: 拒绝入组 (否则 de_thread 完成后
        // 会留下一个停在旧映像的线程; 组退出后会有个永不退出的幽灵线程).
        // 两者都是短暂状态, 可重试, 按 EAGAIN 返回.
        if !child.with_process_mut(|child| child.join_thread_group(group)) {
            return Err(Errno::Eagain.as_ret());
        }
    }

    // 注册到进程表; 失败时回滚组成员身份与 PCB (含内核栈 / cr3 引用).
    if !child.insert() {
        child.with_process_mut(|child| {
            let _ = child.thread_group.leave(child_pid);
        });
        return Err(Errno::Enomem.as_ret());
    }

    // 独立进程 (不带 CLONE_THREAD) 登记到父线程组的 children; 线程不进入
    // `children` — 父进程只收割线程组 (K-02/K-04), 线程退出不产生可 wait 的子进程.
    if !joins_group {
        api::process_with(parent_pid, |p| {
            p.group().add_child(child_pid);
        });
    }

    // K-03: 登记成功后才改写资源归属 —— 此前任何失败路径都无需回滚共享计数.
    vm_child_adopt_resources(flags, child, parent_pid);

    // 添加到调度器
    //
    // K-06 竞态收口: 本线程可能已入组 (`join` 在组退出请求发布前成功) 但登记表
    // 晚于 `process_exit_group` 的成员快照 —— 该快照遍历到时进程表里还没有本
    // TID, SIGKILL 会落空, 组里留下一个永不退出的"幽灵线程". 入队前复查一次组
    // 退出请求: 命中即自挂 SIGKILL, 本线程返回用户态时按致命信号退出.
    child.with_process_mut(|child| {
        if joins_group && child.thread_group.exit_requested() {
            child.signal_pending_set(u32::from(crate::privileged::proc::signal::SIGKILL));
        }
        let _ = child.set_state_safe(ProcessState::Ready);
    });
    api::scheduler_add_to_run_queue(child_pid);
    Ok(())
}

/// 接管或复制父线程的组共享资源 (K-03).
///
/// - `CLONE_SIGHAND` / `CLONE_FILES` / `CLONE_FS` 置位时与父线程共享同一实例;
/// - 未置位时按 fork 语义深拷贝快照 (fd 表逐句柄递增 `OpenFile` 引用).
///
/// 调用点在子 TCB 登记成功之后、置 `Ready` 之前: 子进程已可被进程表查到, 但
/// 尚未进入运行队列, 资源归属改写无并发读者; 此调用之后无失败路径, 不需要
/// 回滚已递增的共享计数.
fn vm_child_adopt_resources(flags: u64, child: &mut ForkChild, parent_pid: u32) {
    child.with_process_mut(|child| {
        let _ = api::process_with(parent_pid, |p| {
            if flags & CLONE_SIGHAND != 0 {
                child.share_signal_actions(&p.sigaction_table);
            } else {
                child.copy_signal_actions_from(&p.sigaction_table);
            }
            if flags & CLONE_FILES != 0 {
                child.share_fd_table(&p.fd_table);
            } else {
                // 递增必须在持源表锁期间完成, 否则并发 close 可先释放该句柄.
                let ops = crate::privileged::fs::current_vfs_ops();
                child.copy_fd_table_from(&p.fd_table, |handle| ops.inc_open_file_ref(handle));
            }
            if flags & CLONE_FS != 0 {
                child.share_fs_context(&p.fs_context);
            } else {
                child.copy_fs_context_from(&p.fs_context);
            }
        });
    });
}

/// `set_robust_list(head, len)` 策略 — 登记当前进程的 robust futex 链表头
///
/// `len` 必须为 `sizeof(struct robust_list_head)` = 24.
/// 登记后由退出路径 (`privileged::proc::robust::exit_cleanup`) 消费:
/// 进程退出时遍历链表, 对本进程持有的 futex 置 `FUTEX_OWNER_DIED` 并唤醒.
///
/// # Errors
///
/// - `len != 24` → `EINVAL`
/// - 当前进程不存在 → `ESRCH`
pub fn set_robust_list_syscall(head: u64, len: u64) -> Result<usize, Errno> {
    const ROBUST_LIST_HEAD_SIZE: u64 = 24;
    if len != ROBUST_LIST_HEAD_SIZE {
        return Err(Errno::Einval);
    }

    let pid = crate::privileged::proc::api::process_get_current_pid();
    crate::privileged::proc::api::process_with(pid, |p| {
        p.robust_head.store(head, Ordering::Release);
        p.robust_len.store(
            crate::functions::intcast::low_u32_from_u64(ROBUST_LIST_HEAD_SIZE),
            Ordering::Release,
        );
    })
    .ok_or(Errno::Esrch)?;
    Ok(0)
}

/// `get_robust_list(pid, head_ptr, len_ptr)` 策略 — 查询目标进程的 robust list 登记
///
/// `pid == 0` 表示当前进程. `head_ptr`/`len_ptr` 为 NULL 时跳过对应写回
/// (Linux 允许).
///
// SIMPLIFIED: 不做跨进程读权限校验 (Linux 要求 PTRACE_MODE_READ); 当前缺
// ptrace attach 关系跟踪 (uid/capability 模型已具备, 无统一判定入口);
// 影响面: 任意进程可探测他进程是否登记 robust list (仅元数据, 非内存内容);
// 何时需扩展: 引入 ptrace attach 关系跟踪与统一判定入口后补 EPERM 判定.
///
/// # Errors
///
/// - `pid < 0` (无负 pid 语义) 或目标进程不存在 → `ESRCH`
/// - 写回失败 → `EFAULT`
pub fn get_robust_list_syscall(pid: i32, head_ptr: u64, len_ptr: u64) -> Result<usize, Errno> {
    if pid < 0 {
        return Err(Errno::Esrch);
    }

    let target = if pid == 0 {
        crate::privileged::proc::api::process_get_current_pid()
    } else {
        pid.cast_unsigned()
    };
    let (head, len) = crate::privileged::proc::api::process_with(target, |p| {
        (
            p.robust_head.load(Ordering::Acquire),
            p.robust_len.load(Ordering::Acquire),
        )
    })
    .ok_or(Errno::Esrch)?;

    if head_ptr != 0 && !crate::privileged::syscall::api::write_struct_to_user(head_ptr, &head) {
        return Err(Errno::Efault);
    }
    if len_ptr != 0 && !crate::privileged::syscall::api::write_struct_to_user(len_ptr, &len) {
        return Err(Errno::Efault);
    }
    Ok(0)
}

/// `arch_prctl(code, addr)` 安全代理 — 用户态 TLS 基址读写
///
/// 委托 privileged `sys_arch_prctl` (TCB: x86_64 写 `MSR_FS_BASE` /
/// aarch64 仅归档 `tls_base`, 二者均更新当前进程 TLS 基址).
///
/// SIMPLIFIED: 仅转发 `ARCH_SET_FS` / `ARCH_GET_FS` 两个码; 影响面:
/// `ARCH_MAP_VDSO_*` / `ARCH_GET_CPUID` 等码返回 `EINVAL`; 何时需扩展:
/// 用户态出现 vdso 地址协商或 cpuid 查询需求时补码表.
///
/// # Errors
///
/// - 底层返回负值 → 转换为对应 `Errno` (如 `ESRCH`/`EFAULT`/`EINVAL`)
pub fn arch_prctl_syscall(code: u64, addr: u64) -> Result<usize, Errno> {
    let ret = crate::privileged::syscall::api::sys_arch_prctl(code, addr);
    if ret < 0 {
        Err(Errno::from_ret(ret))
    } else {
        Ok(crate::functions::intcast::usize_from_i64(ret))
    }
}

/// `clone` 的 `child_stack` 对齐判据.
///
/// 0 表示继承父栈 (fork 语义), 不参与对齐检查; 非零值按 8 字节对齐接受.
/// 单独抽出为纯函数, 使宿主测试可覆盖真实 musl 的 `and -16; sub 8` 形态,
/// 不必在宿主上构造完整进程创建路径.
#[must_use]
fn child_stack_is_aligned(child_stack: u64) -> bool {
    child_stack == 0 || child_stack.is_multiple_of(8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clone_thread_without_vm_is_rejected() {
        let ret = clone_syscall(CLONE_THREAD | CLONE_SIGHAND, 0, 0, 0, 0, 0);
        assert!(matches!(ret, Err(Errno::Einval)));
    }

    #[test]
    fn clone_thread_without_sighand_is_rejected() {
        let ret = clone_syscall(CLONE_THREAD | CLONE_VM, 0, 0, 0, 0, 0);
        assert!(matches!(ret, Err(Errno::Einval)));
    }

    #[test]
    fn clone_vm_without_sighand_is_rejected() {
        let ret = clone_syscall(CLONE_VM, 0, 0, 0, 0, 0);
        assert!(matches!(ret, Err(Errno::Einval)));
    }

    #[test]
    fn clone_exit_signal_out_of_range_is_rejected() {
        let ret = clone_syscall(CLONE_THREAD | CLONE_VM | CLONE_SIGHAND, 0, 0, 0, 0, 65);
        assert!(matches!(ret, Err(Errno::Einval)));
    }

    #[test]
    fn clone_child_stack_accepts_musl_trampoline_shape() {
        // musl `__clone` 先 and -16 再 sub 8: 栈顶是 8 mod 16 的地址.
        assert!(child_stack_is_aligned(0));
        assert!(child_stack_is_aligned(0x1000));
        assert!(child_stack_is_aligned(0x1008));
        assert!(child_stack_is_aligned(0x7FFF_FFFF_F008));
    }

    #[test]
    fn clone_child_stack_rejects_non_eight_byte_alignment() {
        assert!(!child_stack_is_aligned(0x1001));
        assert!(!child_stack_is_aligned(0x1004));
        assert!(!child_stack_is_aligned(0x100C));
    }

    #[test]
    fn clone3_stack_top_uses_stack_size() {
        assert_eq!(clone3_stack_top(0x1000, 0x2000), Ok(0x3000));
        assert_eq!(clone3_stack_top(0x1000, 0), Ok(0x1000));
        assert_eq!(clone3_stack_top(0, 0), Ok(0));
    }

    #[test]
    fn clone3_stack_size_without_stack_is_rejected() {
        assert!(matches!(clone3_stack_top(0, 0x2000), Err(Errno::Einval)));
    }

    #[test]
    fn clone3_stack_top_rejects_overflow() {
        assert!(matches!(clone3_stack_top(u64::MAX, 1), Err(Errno::Einval)));
    }
}
