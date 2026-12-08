//! functions 单测专用临时进程夹具.
//!
//! 历史上 functions 的测试模块直接 `use crate::privileged::proc::raw` 构造
//! 临时 PCB；F2 把 `proc::raw` 封入黑名单后，测试也只经本夹具安装/拆除进程，
//! 不再接触裸指针。

use super::process::Process;
use super::{PROCESS_TABLE, proc_ops};

/// 已登记进进程表的临时进程；`Drop` 无条件移除并释放 PCB、归还 PID.
pub struct TempProcess {
    pid: u32,
    ptr: *mut Process,
    installed: bool,
}

impl TempProcess {
    /// 分配 PID、构造 PCB 并登记进程表；失败返回 `None`（已回滚已做步骤）.
    #[must_use]
    pub fn install(name: &str) -> Option<Self> {
        let pid = PROCESS_TABLE.allocate_pid()?;
        let ptr = proc_ops::raw::alloc_process(pid, name, None);
        if ptr.is_null() {
            PROCESS_TABLE.free_pid(pid);
            return None;
        }
        if !PROCESS_TABLE.insert(ptr) {
            proc_ops::raw::drop_boxed_process(ptr);
            PROCESS_TABLE.free_pid(pid);
            return None;
        }
        Some(Self {
            pid,
            ptr,
            installed: true,
        })
    }

    /// 已安装进程的 PID.
    #[must_use]
    pub fn pid(&self) -> u32 {
        self.pid
    }
}

impl Drop for TempProcess {
    fn drop(&mut self) {
        if self.installed {
            let _ = PROCESS_TABLE.remove(self.pid);
            proc_ops::raw::drop_boxed_process(self.ptr);
            PROCESS_TABLE.free_pid(self.pid);
            self.installed = false;
        }
    }
}
