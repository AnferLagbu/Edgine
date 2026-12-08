//! fork/thread 创建期间的子进程 PCB 所有权句柄.
//!
//! `clone_vm_path` 在把子进程登记进 `PROCESS_TABLE` 之前，需要先构造 PCB、
//! 写 CR3、复制内核栈并初始化上下文。此前的实现把 `*mut Process` 直接交给
//! functions 层，由后者负责失败路径的 `drop_boxed_process`；这既是 F2 边界
//! 穿透，也让“哪条路径拥有 PCB”散落在多个 early-return 分支里。
//!
//! [`ForkChild`] 把这段所有权收进 privileged：未 [`insert`](ForkChild::insert)
//! 的句柄在 `Drop` 中释放 PCB；`insert` 成功即把所有权交给进程表，句柄
//! 转为非拥有者，`Drop` 不再释放。functions 层只能经闭包读写 `Process`，
//! 不接触裸指针。

use core::sync::atomic::Ordering;

use super::proc_ops;
use super::process::Process;
use super::types::ProcessId;

/// 尚未登记进程表的子进程 PCB 所有权句柄.
///
/// 构造后 PCB 归本句柄所有；调用 [`insert`](Self::insert) 成功即移交进程表。
/// 任一路径提前返回时，句柄的 `Drop` 负责释放 PCB（含已分配的内核栈与
/// CR3 持有计数）。
pub struct ForkChild {
    ptr: *mut Process,
    registered: bool,
}

impl ForkChild {
    /// 分配子进程 PCB，写入共享 CR3 并登记地址空间持有计数.
    ///
    /// 返回 `None` 表示 PCB 分配失败，或父 CR3 未处于 PMM 计数态（共享地址
    /// 空间不可安全登记）；两种情况下本函数内部都已回滚并释放半成品 PCB。
    #[must_use]
    pub fn allocate(
        pid: u32,
        name: &str,
        parent: Option<ProcessId>,
        parent_cr3: u64,
    ) -> Option<Self> {
        let ptr = proc_ops::raw::alloc_process(pid, name, parent);
        if ptr.is_null() {
            return None;
        }
        let mut child = Self {
            ptr,
            registered: false,
        };
        child.with_process_mut(|proc| proc.cr3.store(parent_cr3, Ordering::SeqCst));

        if !crate::privileged::mm::pmm::get_pmm()
            .frame_inc(crate::privileged::mm::PhysAddr(parent_cr3))
        {
            // 登记失败 (父 cr3 未处于计数态, 契约违反): 回滚已写入的 cr3,
            // 避免子进程 drop 时误释放父进程地址空间.
            crate::slog_err!(
                Kernel,
                "clone: CLONE_VM 无法登记 cr3 持有者 (cr3={:#X}), 拒绝共享地址空间",
                parent_cr3
            );
            child.with_process_mut(|proc| proc.cr3.store(0, Ordering::SeqCst));
            return None;
        }

        Some(child)
    }

    /// 以只读引用访问本句柄持有的 PCB.
    pub fn with_process<R>(&self, f: impl FnOnce(&Process) -> R) -> R {
        // SAFETY: ptr 由 alloc_process 返回且在本句柄释放前一直有效.
        unsafe { f(&*self.ptr) }
    }

    /// 以可变引用访问本句柄持有的 PCB.
    ///
    /// 句柄在登记前是 PCB 的唯一所有者；登记成功后进程表接管所有权，但
    /// 调用方仍须在子进程进入运行队列前完成最后的状态初始化，此处不向
    /// 其它 CPU 暴露可变引用。
    pub fn with_process_mut<R>(&mut self, f: impl FnOnce(&mut Process) -> R) -> R {
        // SAFETY: ptr 由 alloc_process 返回且在本句柄释放前一直有效.
        unsafe { f(&mut *self.ptr) }
    }

    /// 把 PCB 登记进进程表；成功返回 `true` 并移交所有权.
    pub fn insert(&mut self) -> bool {
        if self.registered {
            return true;
        }
        if proc_ops::process_insert(self.ptr) {
            self.registered = true;
            true
        } else {
            false
        }
    }

    /// 从父进程内核栈复制内容到本子进程内核栈，并重写栈底 canary.
    pub fn copy_kernel_stack_from(&mut self, parent_kstack: u64, stack_size: usize) {
        let child_kernel_sp = self.with_process(|proc| proc.kernel_stack.load(Ordering::SeqCst));
        // 源/目标都从"顶部向下 size"起算: 栈顶上方不属于本栈, 正向拷贝会越界读写.
        proc_ops::raw::copy_kstack(
            child_kernel_sp - stack_size as u64,
            parent_kstack - stack_size as u64,
            stack_size,
        );
        crate::privileged::proc::kernel_stack_write_canary(child_kernel_sp);
    }
}

impl Drop for ForkChild {
    fn drop(&mut self) {
        if !self.registered {
            proc_ops::raw::drop_boxed_process(self.ptr);
        }
    }
}
