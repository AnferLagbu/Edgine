#![deny(missing_docs)]
use super::process::{PROCESS_TABLE, Process};
use super::types::{ProcessId, ProcessState};
use crate::klog_error;
use crate::privileged::mm::KERNEL_BASE;
use crate::privileged::mm::{MmStruct, Vma, VmaType, pmm_alloc_page_phys, pmm_alloc_pages_phys};
use crate::privileged::sync::IrqSpinLock as Mutex;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

/// 进入用户态前待切换的 CR3 (由汇编入口读取并写入控制寄存器)
// SAFETY: FFI 导出函数，通过 C ABI 与外部代码互操作
#[unsafe(no_mangle)]
pub static user_entry_cr3: AtomicU64 = AtomicU64::new(0);

/// 进入用户态后的跳转目标地址 (由汇编入口读取并跳转)
// SAFETY: FFI 导出函数，通过 C ABI 与外部代码互操作
#[unsafe(no_mangle)]
pub static user_entry_target: AtomicU64 = AtomicU64::new(0);

// SAFETY: C ABI 互操作，函数签名与外部代码约定一致
//
// 注: 物理帧的分配 / 归还不走本块 (改走 `mm::pmm_*_phys` 的 Rust 入口), 否则
// `extern "C"` 无 `track_caller` 会把帧所有权归因吞到 `mm/api.rs` 包装层行,
// 三元组就失去了点名争抢双方的能力 (见 `pmm_frame_ownership_test.rs`).
unsafe extern "C" {
    fn vmm_create_user_page_table() -> u64;
    fn vmm_map_page_in_table(table: u64, vaddr: u64, paddr: u64, flags: u64);
    fn vmm_destroy_page_table(cr3: u64);
    fn vmm_get_physical_in_table(table: u64, vaddr: u64) -> u64;
    fn memset(s: *mut core::ffi::c_void, c: i32, n: usize) -> *mut core::ffi::c_void;
    fn memcpy(
        dest: *mut core::ffi::c_void,
        src: *const core::ffi::c_void,
        n: usize,
    ) -> *mut core::ffi::c_void;
    fn kmalloc(size: u64) -> *mut u8;
}

/// 进程/调度规模常量 — 统一从 `super::types` 引用
///
/// 全部进程规模/栈/调度参数已在 `types.rs` 集中 re-export, 本文件仅 `use` 它们,
/// 避免分散定义与影子覆盖问题。
pub use super::types::{
    KERNEL_STACK_SIZE, MAX_OPEN_FILES, MAX_PROCESSES, PAGE_SIZE, SCHED_BOOST_INTERVAL,
    SCHED_LEVEL_0_QUANTUM, SCHED_LEVEL_1_QUANTUM, SCHED_LEVEL_2_QUANTUM, SCHED_LEVEL_3_QUANTUM,
    SCHED_RT_WATCHDOG_TICKS, USER_CODE_BASE, USER_KSTACK_SIZE, USER_STACK_GUARD,
    USER_STACK_MAX_SIZE, USER_STACK_SIZE, USER_STACK_TOP,
};

/// 派生常量: 用户栈自动扩展的下界 (`USER_STACK_TOP` - `USER_STACK_MAX_SIZE`)
pub const USER_STACK_EXPAND_LIMIT: u64 = USER_STACK_TOP - USER_STACK_MAX_SIZE;

/// `PAGE_PRESENT` / WRITABLE / USER — 旧式裸 u64 常量 (保留以兼容 C 端)
/// 业务层推荐使用 `privileged::mm::PageFlags` 类型化抽象, FFI 边界通过 `.bits()` 转换.
#[deprecated(note = "use privileged::mm::PageFlags 替代 (类型安全 + 编译期检查)")]
pub const PAGE_PRESENT: u64 = 1;
#[deprecated(note = "use privileged::mm::PageFlags::WRITABLE 替代")]
/// `PAGE_WRITABLE` 旧式裸值: 页可写
pub const PAGE_WRITABLE: u64 = 2;
#[deprecated(note = "use privileged::mm::PageFlags::USER 替代")]
/// `PAGE_USER` 旧式裸值: 页允许用户态访问
pub const PAGE_USER: u64 = 4;

/// 类型化页面标志 (从 `privileged::mm` 引入, 在 FFI 边界通过 .`bits()` 转 u64)
use crate::privileged::mm::PageFlags;

/// GDT 用户数据段选择子 (Ring 3)
pub const GDT_USER_DATA: u64 = 0x18;
/// GDT 用户代码段选择子 (Ring 3)
pub const GDT_USER_CODE: u64 = 0x20;

/// ELF 程序头类型: 可加载段
pub const PT_LOAD: u32 = 1;

use super::elf::verify::VerifyResult;
/// ELF 头部 / 程序头 — 重导出 elf.rs canonical 定义
///
/// 使用 `privileged::proc::elf::Elf64Header` 作为唯一权威, 避免重复定义
/// 引起字段名不一致 (`machine` vs `e_machine` 等).
pub use super::elf::{Elf64Header as ElfHeader, Elf64Phdr as ElfPhdr};

#[repr(C)]
/// 用户进程创建参数 — 入口地址、名称与代码映像
pub struct UserProcInfo {
    /// 用户态入口地址
    pub entry: u64,
    /// 进程名称 (NUL 补齐)
    pub name: [u8; 64],
    /// 代码映像字节数
    pub code_size: u64,
    /// 代码映像基址 (内核可读指针)
    pub code_data: *const u8,
}

// === 特权层: UserProcess 裸指针/FFI 桥接集中地 ===
//
// 本子模块包含所有与裸指针 (`*mut UserProcess`)、extern "C" FFI 调用
// (kmalloc/memset/memcpy/vmm_*) 相关的 `unsafe` 代码。
//
// 上层 `user_proc.rs` 业务逻辑 (create/enter/setup_user_stack/load_elf_from_memory 等)
// 通过 `raw::UserProcRef` newtype 安全访问 UserProcess 字段, 保持 100% safe Rust。
//
// `unsafe impl Send/Sync` 在本子模块中声明, 因为类型定义本身需要这些 trait
// 才能被 `static USER_PROC_MANAGER` 使用。
pub(crate) mod raw {
    use super::{
        AtomicU32, AtomicU64, MmStruct, NonNull, Ordering, PAGE_SIZE, Process, ProcessId,
        ProcessState, USER_KSTACK_SIZE, UserProcess, kmalloc, memcpy, memset, pmm_alloc_page_phys,
        pmm_alloc_pages_phys, raw, vmm_create_user_page_table, vmm_destroy_page_table,
        vmm_get_physical_in_table, vmm_map_page_in_table,
    };

    // Linux auxv 类型（D3 初始栈）
    pub(crate) const AT_NULL: u64 = 0;
    pub(crate) const AT_PHDR: u64 = 3;
    pub(crate) const AT_PHENT: u64 = 4;
    pub(crate) const AT_PHNUM: u64 = 5;
    pub(crate) const AT_PAGESZ: u64 = 6;
    pub(crate) const AT_BASE: u64 = 7;
    pub(crate) const AT_ENTRY: u64 = 9;
    pub(crate) const AT_UID: u64 = 11;
    pub(crate) const AT_EUID: u64 = 12;
    pub(crate) const AT_GID: u64 = 13;
    pub(crate) const AT_EGID: u64 = 14;
    pub(crate) const AT_HWCAP: u64 = 16;
    pub(crate) const AT_PLATFORM: u64 = 15;
    pub(crate) const AT_CLKTCK: u64 = 17;
    pub(crate) const AT_SECURE: u64 = 23;
    pub(crate) const AT_RANDOM: u64 = 25;
    pub(crate) const AT_HWCAP2: u64 = 26;
    pub(crate) const AT_RSEQ_FEATURE_SIZE: u64 = 27;
    pub(crate) const AT_RSEQ_ALIGN: u64 = 28;
    pub(crate) const AT_EXECFN: u64 = 31;
    pub(crate) const AT_SYSINFO_EHDR: u64 = 33;
    pub(crate) const AUXV_ENTRIES: usize = 21;

    /// 构造本进程的 auxv 静态部分；`AT_EXECFN` / `AT_PLATFORM` / `AT_RANDOM`
    /// 由栈构造器填实际栈地址.
    pub(crate) fn auxv_for(proc_ref: UserProcRef) -> [(u64, u64); AUXV_ENTRIES] {
        let (hwcap, hwcap2) = crate::privileged::cpu::hwcaps();
        let mut auxv = [(0u64, 0u64); AUXV_ENTRIES];
        auxv[0] = (AT_PHDR, proc_ref.load_elf_phdr());
        auxv[1] = (AT_PHENT, proc_ref.load_elf_phentsize());
        auxv[2] = (AT_PHNUM, proc_ref.load_elf_phnum());
        auxv[3] = (AT_PAGESZ, PAGE_SIZE);
        auxv[4] = (AT_BASE, proc_ref.load_elf_interp_base());
        auxv[5] = (AT_ENTRY, proc_ref.load_elf_entry());
        auxv[6] = (AT_UID, 0);
        auxv[7] = (AT_EUID, 0);
        auxv[8] = (AT_GID, 0);
        auxv[9] = (AT_EGID, 0);
        auxv[10] = (AT_HWCAP, hwcap);
        auxv[11] = (AT_PLATFORM, 0);
        auxv[12] = (AT_CLKTCK, 100);
        auxv[13] = (AT_SECURE, 0);
        auxv[14] = (AT_RANDOM, 0);
        auxv[15] = (AT_HWCAP2, hwcap2);
        auxv[16] = (
            AT_RSEQ_FEATURE_SIZE,
            u64::from(crate::privileged::proc::rseq::RSEQ_FEATURE_SIZE),
        );
        auxv[17] = (AT_RSEQ_ALIGN, crate::privileged::proc::rseq::RSEQ_ALIGN);
        auxv[18] = (AT_EXECFN, 0);
        auxv[19] = (AT_SYSINFO_EHDR, crate::privileged::mm::vdso::vdso_address());
        auxv[20] = (AT_NULL, 0);
        auxv
    }

    // === UserProcess 安全访问封装 (Framekernel privilege wrapper) ===
    //
    // `*mut UserProcess` 在用户进程管理中作为索引句柄使用。将其封装为 `UserProcRef`
    // newtype 后, 所有 `unsafe { (*ptr).field }` 集中在 `UserProcRef` 内部方法中。
    //
    // # SAFETY invariant
    // - 调用方必须保证 `*mut UserProcess` 指向一个有效的 `UserProcess` 分配 (kmalloc)。
    // - 通过 USER_PROC_MANAGER.processes BTreeMap 持有的 NonNull 句柄都是有效的。
    #[derive(Clone, Copy)]
    pub struct UserProcRef(*mut UserProcess);

    impl UserProcRef {
        /// 从裸指针构造, 要求调用方提供 SAFETY 保证。
        ///
        /// # Safety
        /// - `ptr` 必须为非空, 指向有效 `UserProcess` 分配
        /// - 在 `UserProcRef` 存活期间, 不会被释放
        #[inline]
        pub unsafe fn new_unchecked(ptr: *mut UserProcess) -> Self {
            Self(ptr)
        }

        /// 访问 pid 字段 (委托到 Process)
        #[inline]
        pub fn pid(&self) -> u32 {
            // SAFETY: `UserProcRef` 不变式 (见本模块 raw 段): 句柄来自 `USER_PROC_MANAGER`
            // 的 BTreeMap, 存活期内分配有效; 本处经 `process()` 访问权威 Process 的原子字段.
            unsafe { (*self.0).process().pid.0 }
        }

        #[inline]
        pub fn set_pid(&self, v: u32) {
            // SAFETY: `UserProcRef` 不变式 (见本模块 raw 段): 句柄来自 `USER_PROC_MANAGER`
            // 的 BTreeMap, 存活期内分配有效; 本处写入其 `process` 指针指向的权威 Process.
            // 注意: Process::pid 是 ProcessId (newtype), 需要通过 ptr::write 更新
            unsafe {
                let proc = (*self.0).process.as_ptr();
                core::ptr::write(&raw mut (*proc).pid, ProcessId(v));
            }
        }

        /// 访问 entry 字段 (读写)
        #[inline]
        pub fn entry(&self) -> u64 {
            // SAFETY: `UserProcRef` 不变式 (见本模块 raw 段): 句柄来自 `USER_PROC_MANAGER`
            // 的 BTreeMap, 存活期内分配有效; 本处只读该分配内的字段.
            unsafe { (*self.0).entry }
        }

        #[inline]
        pub fn set_entry(&self, v: u64) {
            // SAFETY: `UserProcRef` 不变式 (见本模块 raw 段): 句柄来自 `USER_PROC_MANAGER`
            // 的 BTreeMap, 存活期内分配有效; 本处写该分配内的字段.
            unsafe {
                (*self.0).entry = v;
            }
        }

        /// 写入 D3 初始栈所需的 ELF 静态事实.
        #[inline]
        pub fn store_elf_meta(
            &self,
            phdr: u64,
            phnum: u64,
            phentsize: u64,
            entry: u64,
            interp_base: u64,
        ) {
            // SAFETY: `UserProcRef` 不变式保证分配有效；字段只在装载期写入。
            unsafe {
                let proc = &mut *self.0;
                proc.elf_phdr = phdr;
                proc.elf_phnum = phnum;
                proc.elf_phentsize = phentsize;
                proc.elf_entry = entry;
                proc.elf_interp_base = interp_base;
            }
        }

        /// 主映像 `AT_PHDR`.
        #[inline]
        pub fn load_elf_phdr(&self) -> u64 {
            // SAFETY: 同 store_elf_meta；只读.
            unsafe { (*self.0).elf_phdr }
        }

        /// 主映像 `AT_PHNUM`.
        #[inline]
        pub fn load_elf_phnum(&self) -> u64 {
            // SAFETY: 同 store_elf_meta；只读.
            unsafe { (*self.0).elf_phnum }
        }

        /// 主映像 `AT_PHENT`.
        #[inline]
        pub fn load_elf_phentsize(&self) -> u64 {
            // SAFETY: 同 store_elf_meta；只读.
            unsafe { (*self.0).elf_phentsize }
        }

        /// 主映像 `AT_ENTRY`.
        #[inline]
        pub fn load_elf_entry(&self) -> u64 {
            // SAFETY: 同 store_elf_meta；只读.
            unsafe { (*self.0).elf_entry }
        }

        /// 解释器 `AT_BASE`；静态为 0.
        #[inline]
        pub fn load_elf_interp_base(&self) -> u64 {
            // SAFETY: 同 store_elf_meta；只读.
            unsafe { (*self.0).elf_interp_base }
        }

        #[inline]
        pub fn set_create_time(&self, v: u64) {
            // SAFETY: `UserProcRef` 不变式 (见本模块 raw 段): 句柄来自 `USER_PROC_MANAGER`
            // 的 BTreeMap, 存活期内分配有效; 本处写该分配内的字段.
            unsafe {
                (*self.0).create_time = v;
            }
        }

        /// 访问 pwm (委托到 Process)
        #[inline]
        pub fn load_pwm(&self) -> u64 {
            // SAFETY: `UserProcRef` 不变式 (见本模块 raw 段): 句柄来自 `USER_PROC_MANAGER`
            // 的 BTreeMap, 存活期内分配有效; 本处经 `process()` 访问权威 Process 的原子字段.
            unsafe { (*self.0).process().pwm.load(Ordering::SeqCst) }
        }

        #[inline]
        pub fn store_pwm(&self, v: u64) {
            // SAFETY: `UserProcRef` 不变式 (见本模块 raw 段): 句柄来自 `USER_PROC_MANAGER`
            // 的 BTreeMap, 存活期内分配有效; 本处写入其 `process` 指针指向的权威 Process.
            unsafe {
                (*self.0).process().pwm.store(v, Ordering::SeqCst);
            }
        }

        /// 访问 cr3 (委托到 Process)
        #[inline]
        pub fn load_cr3(&self) -> u64 {
            // SAFETY: `UserProcRef` 不变式 (见本模块 raw 段): 句柄来自 `USER_PROC_MANAGER`
            // 的 BTreeMap, 存活期内分配有效; 本处经 `process()` 访问权威 Process 的原子字段.
            unsafe { (*self.0).process().cr3.load(Ordering::SeqCst) }
        }

        #[inline]
        pub fn store_cr3(&self, v: u64) {
            // SAFETY: `UserProcRef` 不变式 (见本模块 raw 段): 句柄来自 `USER_PROC_MANAGER`
            // 的 BTreeMap, 存活期内分配有效; 本处写入其 `process` 指针指向的权威 Process.
            unsafe {
                (*self.0).process().cr3.store(v, Ordering::SeqCst);
            }
        }

        /// 挂接地址空间描述符 (委托到 `Process::mm`)
        #[inline]
        pub fn store_mm(&self, mm: *mut MmStruct) {
            // SAFETY: `UserProcRef` 不变式 (见本模块 raw 段): 句柄来自 `USER_PROC_MANAGER`
            // 的 BTreeMap, 存活期内分配有效; 本处写入其 `process` 指针指向的权威 Process,
            // 并在同一权威对象上分配 per-mm `mm_cid`（`mm` 非空时）.
            unsafe {
                let process = (*self.0).process();
                process.mm.store(mm, Ordering::Release);
                process.assign_mm_cid();
            }
        }

        /// 读取地址空间描述符 (委托到 `Process::mm`; 只读，不改计数)
        #[inline]
        pub fn load_mm(&self) -> *mut MmStruct {
            // SAFETY: `UserProcRef` 不变式 (见本模块 raw 段): 句柄来自 `USER_PROC_MANAGER`
            // 的 BTreeMap, 存活期内分配有效; 本处经 `process()` 读权威 Process 的原子字段.
            unsafe { (*self.0).process().mm.load(Ordering::Acquire) }
        }

        /// 访问 `kernel_stack` (委托到 Process)
        #[inline]
        pub fn load_kernel_stack(&self) -> u64 {
            // SAFETY: `UserProcRef` 不变式 (见本模块 raw 段): 句柄来自 `USER_PROC_MANAGER`
            // 的 BTreeMap, 存活期内分配有效; 本处经 `process()` 访问权威 Process 的原子字段.
            unsafe { (*self.0).process().kernel_stack.load(Ordering::SeqCst) }
        }

        /// 访问用户态 TLS 基址 (委托到 Process)
        #[inline]
        pub fn load_tls_base(&self) -> u64 {
            // SAFETY: `UserProcRef` 不变式 (见本模块 raw 段): 句柄来自 `USER_PROC_MANAGER`
            // 的 BTreeMap, 存活期内分配有效; 本处经 `process()` 访问权威 Process 的原子字段.
            unsafe { (*self.0).process().tls_base.load(Ordering::Acquire) }
        }

        #[inline]
        pub fn store_kernel_stack(&self, v: u64) {
            // SAFETY: `UserProcRef` 不变式 (见本模块 raw 段): 句柄来自 `USER_PROC_MANAGER`
            // 的 BTreeMap, 存活期内分配有效; 本处写入其 `process` 指针指向的权威 Process.
            unsafe {
                (*self.0).process().kernel_stack.store(v, Ordering::SeqCst);
            }
        }

        /// 访问 `user_stack` (委托到 Process)
        #[inline]
        pub fn load_user_stack(&self) -> u64 {
            // SAFETY: `UserProcRef` 不变式 (见本模块 raw 段): 句柄来自 `USER_PROC_MANAGER`
            // 的 BTreeMap, 存活期内分配有效; 本处经 `process()` 访问权威 Process 的原子字段.
            unsafe { (*self.0).process().user_stack.load(Ordering::SeqCst) }
        }

        #[inline]
        pub fn store_user_stack(&self, v: u64) {
            // SAFETY: `UserProcRef` 不变式 (见本模块 raw 段): 句柄来自 `USER_PROC_MANAGER`
            // 的 BTreeMap, 存活期内分配有效; 本处写入其 `process` 指针指向的权威 Process.
            unsafe {
                (*self.0).process().user_stack.store(v, Ordering::SeqCst);
            }
        }

        #[inline]
        pub fn load_stack_bottom(&self) -> u64 {
            // SAFETY: `UserProcRef` 不变式 (见本模块 raw 段): 句柄来自 `USER_PROC_MANAGER`
            // 的 BTreeMap, 存活期内分配有效; 本处只读该分配内的字段.
            unsafe { (*self.0).stack_bottom.load(Ordering::SeqCst) }
        }

        #[inline]
        pub fn store_stack_bottom(&self, v: u64) {
            // SAFETY: `UserProcRef` 不变式 (见本模块 raw 段): 句柄来自 `USER_PROC_MANAGER`
            // 的 BTreeMap, 存活期内分配有效; 本处写该分配内的字段.
            unsafe {
                (*self.0).stack_bottom.store(v, Ordering::SeqCst);
            }
        }

        /// 访问 state (委托到 Process)
        #[inline]
        pub fn store_state(&self, v: u32) {
            // SAFETY: `UserProcRef` 不变式 (见本模块 raw 段): 句柄来自 `USER_PROC_MANAGER`
            // 的 BTreeMap, 存活期内分配有效; 本处写入其 `process` 指针指向的权威 Process.
            unsafe {
                (*self.0).process().state.store(v, Ordering::SeqCst);
            }
        }

        /// 加载进程状态 (委托到 Process)
        #[inline]
        pub fn load_state(&self) -> u32 {
            // SAFETY: `UserProcRef` 不变式 (见本模块 raw 段): 句柄来自 `USER_PROC_MANAGER`
            // 的 BTreeMap, 存活期内分配有效; 本处经 `process()` 访问权威 Process 的原子字段.
            unsafe { (*self.0).process().state.load(Ordering::SeqCst) }
        }

        /// 检查进程是否在运行状态 (Running = 2)
        pub fn is_running(self) -> bool {
            use crate::privileged::proc::types::ProcessState;
            ProcessState::from_u32(self.load_state()).is_alive()
        }

        /// 检查进程是否已退出 (Zombie = 4 或 Terminated = 5)
        pub fn is_exited(self) -> bool {
            use crate::privileged::proc::types::ProcessState;
            let state = ProcessState::from_u32(self.load_state());
            matches!(state, ProcessState::Zombie | ProcessState::Terminated)
        }
    }

    /// 在 `BTreeMap` 中按 pid 索引得到的 `NonNull` 句柄转成安全引用。
    ///
    /// # Safety (内部)
    /// - `nn` 必须由 `USER_PROC_MANAGER` 持有, 指向有效 `UserProcess` 分配。
    pub fn deref_non_null(nn: NonNull<UserProcess>) -> &'static UserProcess {
        // SAFETY: nn is from USER_PROC_MANAGER BTreeMap, allocation outlives the manager.
        unsafe { &*nn.as_ptr() }
    }

    // === FFI 桥接安全包装 (mm/vmm 设备) ===

    /// 释放一个物理页 (来自内核栈)。
    ///
    /// # Safety (内部)
    /// - `phys` 必须为 `alloc_phys_page` 返回的合法物理页基址。
    /// - 仅适用于**单一持有者且未经地址空间映射**的帧 (如内核栈); 已入用户页表
    ///   的帧一律由 `destroy_page_table` 的 leaf 归还路径处理 (带计数门与延迟释放)。
    #[track_caller]
    pub fn free_phys_page(phys: *mut u8) {
        if !phys.is_null() {
            crate::privileged::mm::pmm_free_page_phys(crate::privileged::mm::PhysAddr(phys as u64));
        }
    }

    /// 销毁用户页表 (cr3)。
    ///
    /// # Safety (内部)
    /// - `cr3` 必须为 `vmm_create_user_page_table` 返回的合法页表基址。
    pub fn destroy_user_page_table(cr3: u64) {
        // SAFETY: cr3 是 vmm_create_user_page_table 创建的, 调用方负责所有权释放。
        unsafe { vmm_destroy_page_table(cr3) }
    }

    /// 查询用户页表中虚拟地址对应的物理地址。
    ///
    /// # Safety (内部)
    /// - `cr3` 必须是有效的页表基址。
    pub fn virt_to_phys(cr3: u64, vaddr: u64) -> u64 {
        // SAFETY: cr3 来自 user proc 的 cr3 字段, 已由 vmm_create_user_page_table 创建。
        unsafe { vmm_get_physical_in_table(cr3, vaddr) }
    }

    /// 创建用户页表。
    pub fn create_user_page_table() -> u64 {
        // SAFETY: FFI 调用, 内部保证返回非零 cr3 或 0 表示失败。
        unsafe { vmm_create_user_page_table() }
    }

    /// 分配多页连续物理页。
    ///
    /// # Safety (内部)
    /// - 调用方负责归还; 内核栈页由权威 `Process` 的 `Drop` 统一释放。
    #[track_caller]
    pub fn alloc_phys_pages(count: u64) -> *mut u8 {
        pmm_alloc_pages_phys(usize::try_from(count).unwrap_or(usize::MAX))
            .map_or(core::ptr::null_mut(), |addr| addr.0 as *mut u8)
    }

    /// 分配一页物理页。
    #[track_caller]
    pub fn alloc_phys_page() -> *mut u8 {
        pmm_alloc_page_phys().map_or(core::ptr::null_mut(), |addr| addr.0 as *mut u8)
    }

    /// 在用户页表中建立映射。
    ///
    /// K-1c 起全局根不含用户映射, 此处只写用户页表; 内核态用户内存访问
    /// 统一走 `copy_*_user` 的页表遍历 + 直接映射, 不做第二份写入.
    pub fn vmm_map_user_page(cr3: u64, vaddr: u64, paddr: u64, flags: u64) {
        // SAFETY: cr3 来自 user proc 的 cr3 字段, 已建立。
        unsafe {
            // 整个用户页映射操作保持中断禁用，防止 timer 中断在 VMM 操作间干扰
            let saved_if = crate::arch!(interrupt_disable()) as u64;

            vmm_map_page_in_table(cr3, vaddr, paddr, flags);

            crate::arch!(interrupt_restore(crate::privileged::glue::usize_from_u64(
                saved_if
            )));
        }
    }

    /// 在目标用户页表内批量写入一段字节 (K-2).
    ///
    /// 先把 `[off, off + data.len())` 覆盖的所有 4 KiB 页在 `cr3` 内 pin 住,
    /// 任一页未映射 / 非用户叶子 / 只读 / 直射区外即全部退钉并返回 `false`;
    /// 只有全部 pin 成功后才经直射区别名逐页写入, 因此失败路径不会留下半写.
    /// 跨页与跨 2 MiB 边界由逐页推进自然覆盖.
    pub fn write_user_bytes_in_table(cr3: u64, off: usize, data: &[u8]) -> bool {
        if data.is_empty() {
            return true;
        }
        let start = off as u64;
        let Some(end) = start.checked_add(data.len() as u64) else {
            return false;
        };
        let first = start & !(PAGE_SIZE - 1);
        let last = (end - 1) & !(PAGE_SIZE - 1);
        let Ok(pages) = usize::try_from((last - first) / PAGE_SIZE + 1) else {
            return false;
        };
        let mut pins: alloc::vec::Vec<crate::privileged::mm::pin::PinnedUserFrame> =
            alloc::vec::Vec::new();
        if pins.try_reserve_exact(pages).is_err() {
            return false;
        }
        let page_bytes = crate::privileged::glue::usize_from_u64(PAGE_SIZE);
        let mut va = first;
        while va <= last {
            let Some(pin) = crate::privileged::mm::pin::pin_user_page_in(cr3, va, true) else {
                for pin in pins {
                    pin.unpin();
                }
                return false;
            };
            pins.push(pin);
            va += PAGE_SIZE;
        }
        let mut done = 0usize;
        for (i, pin) in pins.iter().enumerate() {
            let page_va = first + (i as u64) * PAGE_SIZE;
            let page_off = if i == 0 {
                usize::try_from(start - page_va).unwrap_or(0)
            } else {
                0
            };
            let chunk = core::cmp::min(data.len() - done, page_bytes - page_off);
            // SAFETY: pin 已钉住该帧, unpin 前帧不会被归还/重分配; 直射区别名恒映射;
            // page_off + chunk 不超过 4 KiB 页内范围, data 切片在 done..done+chunk 内.
            unsafe {
                core::ptr::copy_nonoverlapping(
                    data.as_ptr().add(done),
                    (pin.phys().to_virt().0 + page_off as u64) as *mut u8,
                    chunk,
                );
            }
            done += chunk;
        }
        for pin in pins {
            pin.unpin();
        }
        done == data.len()
    }

    /// 物理页零初始化 + 映射到用户页表。
    pub fn alloc_zeroed_user_page(cr3: u64, vaddr: u64, flags: u64) -> *mut u8 {
        let page = raw::alloc_phys_page();
        if page.is_null() {
            return page;
        }
        // 清零必须走内核高半区别名: aarch64 的 KPTI EL1 视图按 L1-05 刻意不映射
        // DRAM 恒等块 (内核经 TTBR1 高半区可达), 直接按物理地址写会在内核态触发
        // level-1 翻译故障. 该差异只在首个用户进程建立后暴露 —— 启动期 init 装载
        // 仍处于 TTBR0 恒等映射下, 故 x86_64 (走高半区直射区别名) 无此问题.
        // SAFETY: page 来自 alloc_phys_page (PHYSMAP 高半区别名覆盖全部帧),
        // 别名映射对整页可写.
        unsafe {
            memset(
                raw::phys_to_kern_mut(page as u64, 0).cast::<core::ffi::c_void>(),
                0,
                crate::privileged::glue::usize_from_u64(PAGE_SIZE),
            );
        }
        raw::vmm_map_user_page(cr3, vaddr, page as u64, flags);
        page
    }

    /// 从 ELF 文件复制 chunk 到用户物理页 (通过内核映射)。
    pub fn elf_chunk_copy(
        page_phys: u64,
        off_in_page: u64,
        elf_data: *const u8,
        src_off: usize,
        chunk: u64,
    ) {
        // SAFETY: 物理页 + KERNEL_BASE 偏移后内核可写, elf_data 区间内可读。
        unsafe {
            let dest = raw::phys_to_kern_mut(page_phys, off_in_page);
            let src = raw::elf_ptr_at(elf_data, src_off);
            memcpy(
                dest.cast::<core::ffi::c_void>(),
                src.cast::<core::ffi::c_void>(),
                crate::privileged::glue::usize_from_u64(chunk),
            );
        }
    }

    /// 物理页 → 内核可写指针 (用于代码段 chunk 复制)。
    pub fn phys_to_kern_mut(phys: u64, off: u64) -> *mut u8 {
        (crate::privileged::mm::phys_to_virt(phys) + off) as *mut u8
    }

    /// ELF 文件指针 + 偏移。
    pub fn elf_ptr_at(elf_data: *const u8, off: usize) -> *const u8 {
        // SAFETY: 入口契约要求 `off` 落在 ELF 映像区间内 (`load_elf_segments` 的
        // phdr 边界检查保证); 本处只做指针偏移, 不解引用.
        unsafe { elf_data.add(off) }
    }

    /// 分配内存并清零 (类似 calloc)。
    pub fn alloc_zeroed(size: u64) -> *mut u8 {
        // SAFETY: kmalloc 由 kernel allocator 提供, 调用方负责释放。
        let ptr = unsafe { kmalloc(size) }.cast::<u8>();
        if !ptr.is_null() {
            // SAFETY: ptr 来自 kmalloc, 大小为 size, 清零区间 [ptr, ptr+size) 合法。
            unsafe {
                memset(
                    ptr.cast::<core::ffi::c_void>(),
                    0,
                    crate::privileged::glue::usize_from_u64(size),
                );
            }
        }
        ptr
    }

    /// 分配并构造一个 `UserProcess` 内存, 清零后返回。
    ///
    /// # Arguments
    /// - `process`: 与本 `UserProcess` 镜像关联的权威 `Process` `NonNull` 句柄.
    ///   构造时写入 `UserProcess::process` 字段, 后续通过
    ///   `UserProcess::process()` 安全访问.
    ///
    /// # 返回
    /// 已清零的 `UserProcess` 裸指针; `process` 字段已正确指向传入的 `Process`.
    pub fn alloc_user_process(process: NonNull<Process>) -> Option<*mut UserProcess> {
        let size = core::mem::size_of::<UserProcess>() as u64;
        let ptr = raw::alloc_zeroed(size) as usize as *mut UserProcess;
        if ptr.is_null() {
            None
        } else {
            // SAFETY: ptr 是 `alloc_zeroed(size_of::<UserProcess>())` 返回的已清零块,
            // 写入范围恰为该 layout; `process` 句柄的有效性由 INV-USER-PROC-2 保证
            // (权威 Process 在 UserProcess 存活期内不被释放).
            unsafe {
                core::ptr::write(&raw mut (*ptr).process, process);
            }
            Some(ptr)
        }
    }

    /// 分配一个未初始化的 `Process` (用于 process table)。
    ///
    /// 必须走**全局分配器**: 进程表的权威销毁路径 (`ProcessTable::remove_and_free` /
    /// `dec_ref_and_maybe_free`) 以 `Box::from_raw` 归还, 而全局分配器
    /// (`KernelAllocator`) 的块带尾随归还路由元数据 (载荷后 16 字节), 裸 `kmalloc` 块没有。
    /// 混用会让归还侧把堆上相邻字节当标签; `size > PAGE_THRESHOLD` 时更会按 PMM
    /// 帧归还 —— 把 kmalloc 堆页还给 PMM 后该页可被二次分配并清零, 活堆数据
    /// (如本进程的 `Arc<FsContext>`) 静默消失。K-07b 批2 首次运行时 exec 即踩中。
    ///
    /// 内存未清零: 调用方必须随后以 `init_kernel_process_fields` 整块写入
    /// [`Process::new`], 不允许读取旧值。
    pub fn alloc_kernel_process() -> Option<*mut Process> {
        let layout = alloc::alloc::Layout::new::<Process>();
        // SAFETY: layout 由 `Process` 类型决定且非零; KernelAllocator 契约返回
        // null 或一块满足该 layout 的可写内存.
        let ptr = unsafe { alloc::alloc::alloc(layout) } as usize as *mut Process;
        if ptr.is_null() { None } else { Some(ptr) }
    }

    /// 释放 `alloc_kernel_process` 分配的 `Process` 内存 (回滚路径专用).
    ///
    /// # Safety
    /// - `kproc_ptr` 必须为 `alloc_kernel_process` 返回的合法指针, 且未再被使用.
    ///   调用后该指针失效, 不得再次解引用.
    /// - 仅用于 `UserProcManager::create()` 的失败回滚路径; 成功路径下应
    ///   将其所有权转移给 `PROCESS_TABLE.insert` 或 `destroy` 链路.
    /// - 回滚点全部早于 `init_kernel_process_fields`: 内存仍是未初始化状态,
    ///   因此按 `Process` 布局直接 dealloc, **不得**跑 `Process::drop` 胶水.
    pub unsafe fn free_kernel_process(kproc_ptr: *mut Process) {
        if kproc_ptr.is_null() {
            return;
        }

        // SAFETY: 由本函数的安全契约保证 kproc_ptr 是 alloc_kernel_process 返回且
        // 未再使用的指针; 分配与归还同走全局分配器 (`Layout::new::<Process>()` 对称).
        unsafe {
            alloc::alloc::dealloc(
                kproc_ptr.cast::<u8>(),
                alloc::alloc::Layout::new::<Process>(),
            );
        }
    }

    /// 释放 `alloc_user_process` 分配的 `UserProcess` 镜像内存 (回滚路径专用).
    ///
    /// # Safety
    /// - `proc_ptr` 必须为 `alloc_user_process` 返回的合法指针, 且未再被使用.
    /// - 必须先于 `free_kernel_process` 调用 (LIFO 反序), 以避免
    ///   `UserProcess::process` `NonNull` 字段成为悬挂指针.
    pub unsafe fn free_user_process(proc_ptr: *mut UserProcess) {
        if proc_ptr.is_null() {
            return;
        }

        // SAFETY: 由本函数的安全契约保证 proc_ptr 是 alloc_user_process 返回且未再使用的指针.
        unsafe {
            crate::privileged::mm::kfree(proc_ptr.cast::<u8>());
        }
    }

    /// 从 PID/CR3 构造 `UserProcRef` 用于新创建进程。
    ///
    /// # Safety (内部)
    /// - `proc` 必须为 `alloc_user_process` 返回的合法指针, 拥有完整所有权。
    pub fn new_proc_ref(proc: *mut UserProcess) -> UserProcRef {
        // SAFETY: proc 来自 alloc_user_process, 指向有效 UserProcess 分配。
        unsafe { UserProcRef::new_unchecked(proc) }
    }

    /// 初始化一个新分配的 `Process` (用户进程创建路径)。
    ///
    /// 以 [`Process::new`] 建立**完整默认值** (单一默认来源), 再仅覆盖与本次
    /// 分配相关的字段 (`pwm/cr3/kernel_stack/user_stack/state`)。
    ///
    /// 历史实现直接在 `alloc_zeroed` 内存上逐字段手工初始化, 与 `Process::new`
    /// 构成**平行默认集**: 每当 `Process` 新增字段, 此处必然漏写。已实证的后果是
    /// 漏写 `eevdf_weight` (权重保持 0) ⇒ `calc_vruntime_delta(0)` 异常 ⇒ 该进程
    /// vruntime 暴涨并经 `start_vr = max(vr, min_vr)` 钉死所在核的
    /// `min_vruntime` ⇒ 同核任务永不满足抢占条件 ⇒ 该进程永久饥饿。委托
    /// `Process::new` 后, 此类漂移从根上消除。
    ///
    /// # Safety (内部)
    /// - `kproc_ptr` 必须为 `alloc_kernel_process` 返回的合法指针。`ptr::write`
    ///   覆盖整块 `size_of::<Process>()` 内存且不读取旧值, 故旧内容无需有效。
    pub fn init_kernel_process_fields(
        kproc_ptr: *mut Process,
        pid: u32,
        pwm: u64,
        cr3: u64,
        kstack: u64,
        ustack: u64,
    ) {
        // SAFETY: kproc_ptr 来自 alloc_kernel_process, 指向 size_of::<Process>()
        // 的可写内存; ptr::write 整块覆盖, 不触发旧值 drop/读取。
        unsafe {
            core::ptr::write(kproc_ptr, Process::new(pid, "", None));
            // 覆盖与本次进程分配相关的字段 (其余默认值来自 Process::new)。
            core::ptr::write(&raw mut (*kproc_ptr).pwm, AtomicU64::new(pwm));
            core::ptr::write(
                &raw mut (*kproc_ptr).state,
                AtomicU32::new(ProcessState::Ready as u32),
            );
            core::ptr::write(&raw mut (*kproc_ptr).cr3, AtomicU64::new(cr3));
            core::ptr::write(&raw mut (*kproc_ptr).kernel_stack, AtomicU64::new(kstack));
            // 本路径的内核栈由 `create` 按 USER_KSTACK_SIZE 分配, 释放页数必须
            // 与之同源, 否则 `Process::drop` 会按错误尺寸归还连续页.
            core::ptr::write(
                &raw mut (*kproc_ptr).kstack_pages,
                AtomicU32::new(crate::privileged::glue::low_u32_from_usize(
                    crate::privileged::glue::usize_from_u64(USER_KSTACK_SIZE / PAGE_SIZE),
                )),
            );
            core::ptr::write(&raw mut (*kproc_ptr).user_stack, AtomicU64::new(ustack));
        }
    }
}

use raw::UserProcRef;

/// 用户进程 FFI 桥接缓存 (Framekernel privilege wrapper)
///
/// # 设计: 单源真相 + FFI 镜像
///
/// `Edgine` 进程子系统维护**两个并行结构**:
/// - `Process` (在 `process.rs` 中, 权威单一源) — 全量进程描述符, 包含调度/
///   信号/文件系统/会话等所有元数据, 由 `PROCESS_TABLE` 管理.
/// - `UserProcess` (本结构, FFI 镜像) — 仅缓存进入 Ring 3 路径上**热访问**的
///   字段 (`pid/pwm/cr3/kernel_stack/user_stack/state`), 以及**独占**的 FFI 字段
///   (`entry`、`stack_bottom`、`create_time`).
///
/// # 字段分类
///
/// ## 共享字段 (与 `Process` 重叠, 同步方向: Process → `UserProcess`)
///
/// - `pid`           对应 `Process::pid`
/// - `pwm`           对应 `Process::pwm` (类型 `AtomicU64`)
/// - `cr3`           对应 `Process::cr3` (类型 `AtomicU64`)
/// - `kernel_stack`  对应 `Process::kernel_stack` (类型 `AtomicU64`)
/// - `user_stack`    对应 `Process::user_stack` (类型 `AtomicU64`)
/// - `state`         对应 `Process::state` (类型 `AtomicU32`)
///
/// 共享字段在 `create()` 完成后即与 `Process` 镜像同步; 运行期状态变更
/// 优先写 `Process`, 然后通过 `sync_from_process()` 推送到本镜像.
///
/// ## FFI 独占字段 (本结构独有, 不存在于 `Process`)
///
/// - `entry`         — asm 跳转入口, 由 `enter()` 读取并跳转
/// - `stack_bottom`  — 用户栈底地址, `setup_user_stack()` 计算依据
/// - `create_time`   — 进程创建时间戳, 调度/审计用
///
/// # 不变量 (INV-USER-PROC)
///
/// 1. **同步不变量**: 本结构共享字段值与 `Process` 对应字段**最终一致**.
///    同步通过 `sync_to_process()` / `sync_from_process()` 显式调用完成.
/// 2. **生命周期不变量**: `process` `NonNull` 指向的 `Process` 存活期 ≥ 本结构.
///    销毁本结构前必须先从 `USER_PROC_MANAGER.processes` 移除条目.
/// 3. **FFI 安全不变量**: `#[repr(C)]` 保持稳定的内存布局, 避免跨 FFI 边界时
///    Rust 端重新布局导致 C 端解析错误.
// SAFETY: UserProcess::process 字段存储 NonNull<Process> 句柄, 不持有所有权.
//         共享字段 (pid/pwm/cr3/kstack/ustack/state) 均为 Atomic* 或 u32, 满足 Send.
//         FFI 独占字段 (entry/stack_bottom/create_time) 均为 u64, 满足 Send.
// SAFETY: UserProcess 含裸指针, 但所有可变访问通过 USER_PROC_MANAGER 锁保护;
//         裸指针仅在锁内解引用, 不会跨线程无锁访问.
//         综合: UserProcess 可在线程间安全转移.
unsafe impl Send for UserProcess {}
// SAFETY: 同上, Sync 安全性由外部锁保证.
unsafe impl Sync for UserProcess {}
/// 用户态进程句柄 — 封装用户态进程特有的 FFI 独占状态, 并持有指向权威 [`Process`] 的引用。
#[repr(C)]
pub struct UserProcess {
    /// ✅ 权威引用: 指向 `PROCESS_TABLE` 中对应的 `Process`.
    ///
    /// 持有 `NonNull` 而非裸指针, 表达"一定有值"的语义;
    /// 构造时强制调用方提供 `Process` 句柄, 杜绝悬垂.
    pub(crate) process: NonNull<Process>,

    // === FFI 独占字段 (用户态特有, 不存在于 Process) ===
    /// asm 跳转入口地址 (由 `enter()` 读取并执行 `jmp entry`).
    pub entry: u64,
    /// 用户栈底虚拟地址, `setup_user_stack()` 据此计算 argv/envp 摆放位置.
    pub stack_bottom: AtomicU64,
    /// 进程创建时间戳 (ticks). 调度/审计用, 不属于 Process 状态.
    pub create_time: u64,

    // === D3 初始栈 auxv 的静态事实 (装载时写入, exec 后不再变化) ===
    /// 主映像程序头表在用户地址空间中的地址 (`AT_PHDR`).
    pub elf_phdr: u64,
    /// 主映像程序头表项数 (`AT_PHNUM`).
    pub elf_phnum: u64,
    /// 主映像程序头表项大小 (`AT_PHENT`).
    pub elf_phentsize: u64,
    /// 主映像入口 (`AT_ENTRY`).
    pub elf_entry: u64,
    /// 解释器装载基址 (`AT_BASE`); 静态映像为 0.
    pub elf_interp_base: u64,
}

impl UserProcess {
    /// 获取权威 `Process` 引用.
    ///
    /// # Returns
    /// 对 `PROCESS_TABLE` 中存储的 `Process` 的 `&'static` 引用 (非空保证由
    /// `NonNull` 字段提供).
    pub fn process(&self) -> &Process {
        // SAFETY: UserProcess::process NonNull 字段的不变量 (INV-USER-PROC-2)
        // 保证其指向的 Process 在 UserProcess 存活期间有效.
        unsafe { self.process.as_ref() }
    }
}

/// 用户进程管理器 — 维护 pid 到 [`UserProcess`] 的映射, 并跟踪当前进程。
#[repr(C)]
pub struct UserProcManager {
    current: AtomicU64,
    // 使用 NonNull<UserProcess> 替代 *mut UserProcess,
    // 使 BTreeMap 自动实现 Send + Sync (NonNull: Send + Sync when T: Send + Sync)。
    processes: Mutex<alloc::collections::BTreeMap<u32, NonNull<UserProcess>>>,
}

// SAFETY: UserProcManager 始终通过静态 USER_PROC_MANAGER 访问.
// 所有变更都走 Mutex, NonNull 指针指向的 UserProcess 对象
// SAFETY: UserProcManager 含裸指针 HashMap, 但所有访问通过自身 Mutex 保护.
//         字段均为 Atomic* 或普通整数.
unsafe impl Send for UserProcManager {}
// SAFETY: 同上, 外部锁保证并发安全.
unsafe impl Sync for UserProcManager {}

impl Default for UserProcManager {
    fn default() -> Self {
        Self::new()
    }
}

/// 为进程映射固定的 `rt_sigreturn` 跳板页 (只读可执行).
///
/// 两架构的信号返回都不能把跳板代码写在用户栈上: 线程栈/BSS 是 NX 数据页,
/// 执行跳板会触发取指异常. 固定页放在 0x500000 (`USER_CODE_BASE` 与 heap
/// base 0x600000 之间), 只读可执行, fork 走 `COW` 克隆的 `frame_inc/frame_dec`
/// 正常共享.
#[cfg(any(test, feature = "host-test"))]
#[must_use]
pub fn map_sigreturn_trampoline(cr3: u64) -> bool {
    // host-test: 无真实页表/PMM, 固定跳板页映射视为成功; 帧写入仍走
    // copy_to_user 的真实用户指针校验.
    let _ = cr3;
    true
}

/// 在用户页表中映射固定 `rt_sigreturn` 跳板页 (真实页表路径).
#[cfg(not(any(test, feature = "host-test")))]
#[must_use]
pub fn map_sigreturn_trampoline(cr3: u64) -> bool {
    use crate::privileged::config::memory::PAGE_SIZE;
    use crate::privileged::mm::{PageFlags, VirtAddr, Vmm};
    const ADDR: u64 = super::signal::SIGRETURN_TRAMPOLINE_ADDR;
    static MAP_LOCK: Mutex<()> = Mutex::new(());
    let _guard = MAP_LOCK.lock();
    if cr3 == 0 {
        return false;
    }
    if Vmm::translate_in_pml4(cr3, VirtAddr(ADDR)).is_some() {
        return true;
    }
    let page = raw::alloc_phys_page();
    if page.is_null() {
        return false;
    }
    let phys = page as u64;
    // SAFETY: page 是 PMM 刚分配的单页物理帧; phys_to_kern_mut 走 PHYSMAP
    // 高半区别名, 在 aarch64 KPTI EL1 视图下同样可达; 写入范围严格一页.
    unsafe {
        let dst = raw::phys_to_kern_mut(phys, 0);
        core::ptr::write_bytes(dst, 0, crate::privileged::glue::usize_from_u64(PAGE_SIZE));
        core::ptr::copy_nonoverlapping(
            super::signal::SIGRETURN_TRAMPOLINE.as_ptr(),
            dst,
            super::signal::SIGRETURN_TRAMPOLINE_SIZE,
        );
    }
    // 只读可执行: PRESENT|USER, 不带 WRITABLE/NX.
    raw::vmm_map_user_page(
        cr3,
        ADDR,
        phys,
        (PageFlags::PRESENT | PageFlags::USER).bits(),
    );
    if Vmm::translate_in_pml4(cr3, VirtAddr(ADDR)).is_some() {
        true
    } else {
        raw::free_phys_page(page);
        false
    }
}

impl UserProcManager {
    /// 构造空的管理器 (映射表为空, 当前进程未设置)
    #[must_use]
    pub const fn new() -> Self {
        Self {
            current: AtomicU64::new(0),
            processes: Mutex::new(alloc::collections::BTreeMap::new()),
        }
    }

    /// 初始化占位 (`const` 构造已完成全部初始化, 此处无额外动作)
    pub fn init() {}

    /// 销毁已退出进程的镜像记录: 摘除索引并归还 `UserProcess` 分配.
    ///
    /// 本函数**不触碰地址空间与内核栈** — 两者所有权都归权威 `Process`:
    ///
    /// - cr3 的减计与销毁只在 `Process::drop` (A-8). 镜像字段是非拥有句柄,
    ///   这里再减一次会与 `drop` 争同一计数槽: 两次调用之间该帧可被其他核
    ///   重新分配, 第二次递减把新持有者的计数抹到 0 并销毁其在用页表.
    /// - 用户栈物理页由 `destroy_page_table` 拆表时逐 USER leaf 走 `frame_dec`
    ///   归零门 + 延迟释放 (`vmm_x86_64.rs`), 内核栈由 `Process::drop` 按分配时
    ///   记录的页数单点归还 (线程 TCB 没有镜像, 镜像路径无法覆盖).
    ///
    /// 用户帧归还的取证与回归锁见 `host-tests/tests/user_proc_frame_release_test.rs`.
    fn destroy(&self, proc: NonNull<UserProcess>) {
        // SAFETY: proc 是 NonNull<UserProcess>, 由 kmalloc 分配并插入
        // BTreeMap, 在 destroy 前始终有效.
        let proc_ref = unsafe { raw::UserProcRef::new_unchecked(proc.as_ptr()) };

        // 仅销毁已退出的进程
        if !proc_ref.is_exited() {
            return;
        }

        // A-9: 摘表与释放镜像分配配对. 先摘表 (持锁) 再释放: 摘除后不存在新的
        // 持有者, 释放早于上游 `Box::from_raw(Process)` —— 镜像先于权威对象
        // 消失 (INV-USER-PROC #2), 镜像字段为非拥有句柄, 释放不触发析构.
        let pid = proc_ref.pid();
        let removed = self.processes.lock().remove(&pid).is_some();
        if removed {
            // SAFETY: proc 由 alloc_user_process 分配且由 BTreeMap 条目唯一持有;
            // 条目已摘除, 本函数不再解引用 proc_ref.
            unsafe {
                raw::free_user_process(proc.as_ptr());
            }
        }
    }

    /// 丢弃一个**从未运行**的进程: 先如实标记终止状态, 再交给权威销毁单源.
    ///
    /// `create()` 完成两张表注册时把状态置 `Ready`, 而 [`Self::destroy`] 的门是
    /// `is_exited()` (仅 `Zombie` / `Terminated` 放行)。未曾运行即失败的进程直接
    /// 走销毁入口会得到一次**静默空返回** —— 页表与已映射用户页、内核栈、两张表
    /// 条目、PID 全部泄漏 (登记见
    /// `docs/plan/net-e2e-tcp-echo-flakiness.md` §6 P-16)。本函数不放宽那道门
    /// (它同时服务 `wait4` 与周期僵尸回收), 而是把状态写成它的真实语义:
    /// 该进程已终止且从未运行。
    ///
    /// 随后的 `PROCESS_TABLE::remove_and_free` 是生产退出的唯一销毁入口 (清理
    /// 通知 + 引用递减 + 镜像 destroy + `Box::from_raw` + PID 回收)。在这里
    /// 重抄一遍归还顺序等于再造一份平行实现 —— 正是本轮 `destroy` 旧用户栈
    /// pre-free 循环造成 double free 的形状。
    fn discard_unrun_process(proc_ref: UserProcRef) {
        let pid = proc_ref.pid();
        // 状态写入经 `store_state` 委托到权威 `Process::state` (见上方访问器),
        // 不存在镜像与权威两份状态分裂。
        proc_ref.store_state(crate::privileged::proc::types::ProcessState::Zombie as u32);
        PROCESS_TABLE.remove_and_free(pid);
    }

    /// 丢弃指定 PID 的**从未运行**进程 (装配失败回滚 / exec 交接后的临时进程).
    ///
    /// 与 `destroy_by_pid` 的区别: 后者只接受已退出进程 (`Zombie` /
    /// `Terminated`), 对 `Ready` 状态静默返回; 本入口把状态改写为真实语义
    /// (已终止且从未运行) 后走同一销毁单源, 因此镜像条目与 PCB 都必然回收.
    pub fn discard_unrun(&self, pid: u32) {
        // 取句柄与销毁分独立语句: guard 随本语句结束释放, `remove_and_free`
        // 下游的 `destroy` 会重取同一把锁, 写在 `if let` scrutinee 中会自锁死.
        let proc = self.processes.lock().get(&pid).copied();
        if let Some(proc) = proc {
            // SAFETY: proc 来自 BTreeMap, 在 `remove_and_free` 释放前有效.
            let proc_ref = unsafe { raw::UserProcRef::new_unchecked(proc.as_ptr()) };
            Self::discard_unrun_process(proc_ref);
        } else {
            // 镜像缺失 (线程 TCB 无镜像 / 已被摘除): 仍须回收权威 PCB.
            PROCESS_TABLE.remove_and_free(pid);
        }
    }

    /// 获取进程裸指针 (向后兼容接口)。
    /// 内部存储为 `NonNull`, 转为 *mut 供外部调用。
    pub fn get(&self, pid: u32) -> Option<*mut UserProcess> {
        self.processes.lock().get(&pid).map(|n| n.as_ptr())
    }

    /// 取指定进程的 auxv 静态部分；进程不存在时返回全零（调用方随后会失败）.
    pub fn auxv_for_pid(&self, pid: u32) -> [(u64, u64); raw::AUXV_ENTRIES] {
        let Some(proc) = self.get(pid) else {
            return [(0, 0); raw::AUXV_ENTRIES];
        };
        // SAFETY: proc 来自 manager 的 BTreeMap，在 `get` 返回后到本函数结束前
        // 调用方未销毁该进程；只读元数据.
        let proc_ref = unsafe { raw::UserProcRef::new_unchecked(proc) };
        raw::auxv_for(proc_ref)
    }

    /// 通过闭包安全访问进程
    pub fn with_process<F, R>(&self, pid: u32, f: F) -> Option<R>
    where
        F: FnOnce(&UserProcess) -> R,
    {
        let processes = self.processes.lock();
        processes.get(&pid).map(|ptr| {
            // SAFETY: ptr 来自 BTreeMap 中的 NonNull<UserProcess>.
            // 进程存活于 manager 的整个生命周期; 持锁时
            // 进程永不被释放.
            f(raw::deref_non_null(*ptr))
        })
    }

    /// 销毁指定 pid 的非运行进程 (Zombie/Terminated)
    pub fn destroy_by_pid(&self, pid: u32) {
        // 先在独立语句中取句柄 (guard 随该语句结束释放), 再进入 destroy —
        // destroy 内部会重新获取同一把 IrqSpinLock; 若把取句柄写在 `if let`
        // 的 scrutinee 中, guard 会存活到 then 块结束, 造成同锁自锁死.
        let proc = self.processes.lock().get(&pid).copied();
        if let Some(proc) = proc {
            // SAFETY: proc 来自 BTreeMap 中的 NonNull, 进程存活期间有效.
            let proc_ref = unsafe { raw::UserProcRef::new_unchecked(proc.as_ptr()) };
            // 仅销毁非运行状态的进程 (Zombie/Terminated)
            if !proc_ref.is_running() {
                self.destroy(proc);
            }
        }
    }

    /// 替换进程的用户地址空间 (execve 路径).
    ///
    /// 销毁旧页表 (旧用户栈页作为 USER leaf 由其单源归还), 然后将
    /// `CR3/entry/user_stack/stack_bottom` 更新为新值. 不移除 `BTreeMap` 条目,
    /// 不释放内核栈, 不改变 PID — 保持 POSIX execve 语义 (PID 不变).
    ///
    /// K-06: 调用线程可能没有镜像 (`CLONE_THREAD` 线程不建 `UserProcess`),
    /// 此时先按权威 `Process` 补建镜像再替换 —— 否则替换被静默跳过, 旧地址
    /// 空间照用且新映像泄漏, 随后的 `enter` 也找不到入口. 返回 `false` 表示
    /// 进程不在表中或镜像补建失败 (调用方保留原映像并回滚临时进程).
    #[must_use]
    pub fn replace_user_space(
        &self,
        pid: u32,
        new_cr3: u64,
        new_entry: u64,
        new_user_stack: u64,
        new_stack_bottom: u64,
        new_mm: *mut MmStruct,
    ) -> bool {
        let Some(kproc) = PROCESS_TABLE.get(pid) else {
            return false;
        };
        // SAFETY: PROCESS_TABLE.get 只返回有效条目的非空指针.
        let kproc_nn = unsafe { NonNull::new_unchecked(kproc) };

        // 取句柄与补建分成独立语句: 锁守卫随本语句结束释放, 补建分支内再次
        // 取同一把锁不会自锁死 (`if let` 直接把 `lock()` 写在 scrutinee 中的
        // 写法依赖 edition 2024 的临时量丢弃顺序, 这里不押注该细节).
        let existing = self.processes.lock().get(&pid).copied();
        let proc = if let Some(proc) = existing {
            proc
        } else {
            // 镜像的 pid/pwm/cr3/kernel_stack/state 均委托权威 Process,
            // 这里只初始化镜像独占字段; 分配失败按 fail-closed 返回.
            let Some(proc_ptr) = raw::alloc_user_process(kproc_nn) else {
                return false;
            };
            // SAFETY: alloc_user_process 仅在分配成功时返回非空指针.
            let proc_nn = unsafe { NonNull::new_unchecked(proc_ptr) };
            let adopted = raw::new_proc_ref(proc_ptr);
            adopted.set_entry(new_entry);
            adopted.store_user_stack(new_user_stack);
            adopted.store_stack_bottom(new_stack_bottom);
            adopted.set_create_time(crate::privileged::timer::get_ticks());
            self.processes.lock().insert(pid, proc_nn);
            proc_nn
        };
        // SAFETY: proc 来自 BTreeMap 中的 NonNull, 进程存活期间有效.
        let proc_ref = unsafe { UserProcRef::new_unchecked(proc.as_ptr()) };

        // D7 R1: exec 替换地址空间, 旧 rseq 用户区随旧页表失效; 先摘除注册,
        // 不再向旧地址写清理值 (旧地址空间即将销毁).
        super::rseq::reset_registration(pid);

        // M5: exec 换 mm. 旧 mm 的这份进程引用在本函数末尾注销; 新 mm 的所有权
        // 由装载临时进程「移动」过来 (不增计数, 调用方随后清空源槽位). 先读旧指针,
        // 避免 store 之后无从得知该注销哪一份.
        let old_mm = proc_ref.load_mm();

        // 1. 销毁旧用户页表 (计数归零才销毁: 旧表可能被 CLONE_VM 兄弟进程共享).
        //    exec 下权威 `Process` 存活且 cr3 字段即将被新值覆盖, 其 `Drop` 只会
        //    看到新表 —— 旧表的这次减计是本进程所持引用的唯一注销点 (镜像
        //    destroy 不再减计, 见 A-8). 旧用户栈物理页由 `destroy_page_table`
        //    按 leaf 归还 (单一实现 + 计数门 + 延迟释放).
        let old_cr3 = proc_ref.load_cr3();
        if old_cr3 != 0
            && crate::privileged::mm::pmm::get_pmm()
                .frame_dec(crate::privileged::mm::PhysAddr(old_cr3))
        {
            // SAFETY: old_mm 是本进程此前持有的有效引用, old_cr3 是本进程旧页表根;
            // 本分支是旧页表的最后持有者 (frame_dec 归零), 销毁前按 VMA 注销
            // 文件映射的 Page Cache 持有.
            unsafe {
                crate::privileged::mm::release_file_mappings(old_mm, old_cr3);
            }
            raw::destroy_user_page_table(old_cr3);
        }

        // 2. 更新为新的地址空间 (UserProcRef 已委托到 Process, 无需重复写入)
        proc_ref.store_cr3(new_cr3);
        proc_ref.set_entry(new_entry);
        proc_ref.store_user_stack(new_user_stack);
        proc_ref.store_stack_bottom(new_stack_bottom);
        // exec 的新 MmStruct 由临时进程在装载期建立；换表必须同步换 mm，
        // 否则当前进程仍指向旧映像的 VMA/brk/mmap 描述，mprotect 与缺页
        // 会按旧描述判定（RELRO 区间无 VMA ⇒ ENOMEM）。所有权随地址空间
        // 一起转移：调用方随后清空临时进程的 mm 槽位。
        //
        // PF-12b: 这一次写必须在进程表锁内完成 —— 跨进程 `/proc/<pid>/maps`
        // 的读侧是「表锁内 load + mm_retain」两段式, 只有写侧入同一把锁, 读者
        // 才不可能在 load 之后、retain 之前被本函数把旧 mm 释放掉 (UAF).
        // 只入这一次写: `mm_release(old_mm)` 与旧页表销毁仍在锁外, 否则构成
        // 「7 → 3」降序取锁, 静态倒序腿必红.
        let swapped = PROCESS_TABLE.with_process(pid, |p| {
            // 旧 mm 仍由本进程持有效引用：先归还旧 per-mm 槽位，再换指针并
            // 为新 mm 分配编号. 两次原子位图操作都在进程表锁内完成，跨进程
            // `/proc/<pid>/maps` 读侧不会看到 mm 与 mm_cid 不匹配.
            p.clear_mm_cid();
            p.mm.store(new_mm, Ordering::Release);
            p.assign_mm_cid();
            true
        });
        // 换表时进程表项必须存在 (调用者就是当前进程); 缺失即状态机损坏.
        debug_assert!(swapped.is_some(), "exec 换表: 进程表项在换表途中消失");
        // M5: 注销旧 mm 的本进程引用。fork 子进程 / CLONE_VM 兄弟各持一份,
        // 若旧 mm 仍被它们使用, 计数不归零, 本步只减一; 归零才回收 VMA 容器.
        if !old_mm.is_null() {
            // SAFETY: old_mm 是本进程此前持有的有效引用 (装载 / fork 继承时登记);
            // 本步是它的唯一注销点, 且已换成 new_mm, 之后不再解引用旧指针.
            unsafe { crate::privileged::mm::mm_release(old_mm) };
        }
        true
    }

    /// 按 `info` 创建用户进程 (分配 PID / 页表 / 内核栈), 失败返回 `None`
    pub fn create(&self, info: &UserProcInfo, pwm: u64) -> Option<*mut UserProcess> {
        // ✅ 单源真相: 优先分配权威 Process, 再分配 UserProcess 镜像并关联.
        //    此顺序保证 UserProcess::process NonNull 字段构造时即指向有效 Process.
        let kproc_ptr = raw::alloc_kernel_process()?;
        // SAFETY: alloc_kernel_process 成功时保证返回非空指针
        let kproc_nn = NonNull::new(kproc_ptr)?;

        // 分配并清零 UserProcess 内存, 关联权威 Process 句柄
        let proc_ptr = raw::alloc_user_process(kproc_nn)?;
        let proc = raw::new_proc_ref(proc_ptr);

        // 创建用户页表 (暂存到局部变量, 稍后通过 init_kernel_process_fields 写入 Process)
        let cr3_val = raw::create_user_page_table();
        if cr3_val == 0 {
            // 失败回滚 (DECISION-027): 页表创建失败, 必须释放已分配的
            // UserProcess + Process 内存. 顺序为 LIFO 反序: 先 UserProcess
            // (避免 process NonNull 字段成为悬挂), 再 Process.
            // SAFETY: proc_ptr / kproc_ptr 均来自上方 alloc_user_process /
            // alloc_kernel_process 的成功返回, 尚未被其他路径释放; 按 LIFO 反序归还.
            unsafe {
                raw::free_user_process(proc_ptr);
                raw::free_kernel_process(kproc_ptr);
            }
            return None;
        }

        // 分配用户栈
        let stack_pages = raw::alloc_phys_pages((USER_STACK_SIZE + USER_STACK_GUARD) / PAGE_SIZE);
        if stack_pages.is_null() {
            // 失败回滚: 用户栈物理页分配失败, 销毁页表并释放结构内存.
            if crate::privileged::mm::pmm::get_pmm()
                .frame_dec(crate::privileged::mm::PhysAddr(cr3_val))
            {
                raw::destroy_user_page_table(cr3_val);
            }
            // SAFETY: 同上方回滚路径 — 两个指针均来自成功分配且尚未释放, LIFO 反序归还.
            unsafe {
                raw::free_user_process(proc_ptr);
                raw::free_kernel_process(kproc_ptr);
            }
            return None;
        }

        let stack_phys = stack_pages as u64;
        // ASLR: 随机化栈顶地址
        let aslr_stack_top = crate::privileged::config::aslr_stack_top();
        let stack_virt = aslr_stack_top - USER_STACK_SIZE - USER_STACK_GUARD;

        crate::klog_boot_info!(
            "[USER] create: mapping user stack: aslr_top={:#X} stack_virt={:#X} stack_phys={:#X} pages={}",
            aslr_stack_top,
            stack_virt,
            stack_phys,
            USER_STACK_SIZE / PAGE_SIZE
        );

        for i in 0..(USER_STACK_SIZE / PAGE_SIZE) {
            let svirt = stack_virt + USER_STACK_GUARD + i * PAGE_SIZE;
            let sphys = stack_phys + i * PAGE_SIZE;

            raw::vmm_map_user_page(
                cr3_val,
                svirt,
                sphys,
                (PageFlags::PRESENT | PageFlags::WRITABLE | PageFlags::USER).bits(),
            );
        }

        // 验证用户栈映射是否成功
        let check_virt = aslr_stack_top - PAGE_SIZE; // 检查栈顶第一页
        let check_phys = raw::virt_to_phys(cr3_val, check_virt);
        crate::klog_boot_info!(
            "[USER] create: verify stack mapping: virt={:#X} -> phys={:#X} {}",
            check_virt,
            check_phys,
            if check_phys != 0 { "✓" } else { "✗ FAILED" }
        );

        // 关键修复: user_stack 必须指向栈顶的**已映射地址**，而非 guard page 边界。
        // aslr_stack_top 是栈顶边界（未映射），iretq 后第一次 push 会触发 #PF。
        // 已映射栈页范围: [stack_virt + USER_STACK_GUARD, stack_virt + USER_STACK_GUARD + USER_STACK_SIZE)
        // 栈顶已映射地址 = stack_virt + USER_STACK_GUARD + USER_STACK_SIZE - 8（考虑 8 字节对齐）。
        let initial_rsp = stack_virt + USER_STACK_GUARD + USER_STACK_SIZE - 8;
        let initial_stack_bottom = stack_virt + USER_STACK_GUARD;

        // 分配内核栈
        let kstack = raw::alloc_phys_pages(USER_KSTACK_SIZE / PAGE_SIZE);
        if kstack.is_null() {
            // 失败回滚: 内核栈物理页分配失败, 释放栈页+页表+结构内存.
            // 顺序仍为 LIFO 反序: 物理资源 → 镜像 → 权威结构.
            //
            // 只归还**未映射**的 guard 尾页: 前 USER_STACK_SIZE/PAGE_SIZE 页已
            // `vmm_map_user_page` 进 cr3, 所有权属地址空间, 由下一步的
            // `destroy_user_page_table` 逐 USER leaf 走 `frame_dec` 门 + 延迟释放.
            // 在此再还一次即与销毁路径争同一帧 (与 `destroy` 旧的用户栈 pre-free
            // 循环同形, 见 `user_proc_frame_release_test.rs`).
            raw::free_phys_page((stack_pages as u64 + USER_STACK_SIZE) as *mut u8);
            if crate::privileged::mm::pmm::get_pmm()
                .frame_dec(crate::privileged::mm::PhysAddr(cr3_val))
            {
                raw::destroy_user_page_table(cr3_val);
            }
            // SAFETY: 同上方回滚路径 — 两个指针均来自成功分配且尚未释放, LIFO 反序归还.
            unsafe {
                raw::free_user_process(proc_ptr);
                raw::free_kernel_process(kproc_ptr);
            }
            return None;
        }
        let kstack_top = crate::privileged::mm::phys_to_virt(kstack as u64) + USER_KSTACK_SIZE;
        crate::klog_boot_info!(
            "[USER] create: kstack_phys={:#X} kstack_top={:#X} (KERNEL_BASE={:#X})",
            kstack as u64,
            kstack_top,
            KERNEL_BASE
        );
        crate::privileged::proc::kernel_stack_write_canary(kstack_top);

        // ✅ PID 分配延后到所有内存/页表/栈资源就绪后:
        //   避免 `alloc_kernel_process` 或 `alloc_user_process` 失败时, 已分配
        //   的 PID 留在 next_pid 计数器中造成 PID 泄漏. 早期失败 (页表/栈分配)
        //   只回滚物理页与页表, 不需要回滚 PID.
        let pid = PROCESS_TABLE.allocate_pid()?;

        // 在权威 Process 上批量初始化基本字段 (通过 init_kernel_process_fields)
        raw::init_kernel_process_fields(kproc_ptr, pid, pwm, cr3_val, kstack_top, initial_rsp);

        // 通过 UserProcRef 设置 UserProcess 独占字段
        proc.set_pid(pid);
        proc.set_entry(info.entry);
        proc.store_pwm(pwm);
        proc.store_state(1);
        proc.store_cr3(cr3_val);
        proc.store_kernel_stack(kstack_top);
        proc.store_user_stack(initial_rsp);
        proc.store_stack_bottom(initial_stack_bottom);
        proc.set_create_time(crate::privileged::timer::get_ticks());

        self.processes.lock().insert(pid, NonNull::new(proc_ptr)?);

        // 插入 PROCESS_TABLE 完成权威注册.
        PROCESS_TABLE.insert(kproc_ptr);

        Some(proc_ptr)
    }

    /// 为用户进程填充"首次被调度即进入用户态"所需的 `ProcessContext`.
    ///
    /// 用户进程创建时 `context` 由 `init_kernel_process_fields` 显式清零, 设计上
    /// 只经 `enter_user_asm` 直接 iretq 进用户态, 不经 `process_switch_asm`. 但
    /// `enter_user_process` 只标 `current` / 投送屏障, **不入树**; 此后任何把它
    /// 拣上核的调度路径都以 `process_switch_asm` 的用户态出口恢复上下文 ——
    /// `context` 全零即 `mov cr3,0` → #PF → double fault → triple fault.
    /// 填充它维持 "可运行 ⇒ 上下文有效" 不变式, 与是否入过树无关.
    ///
    /// 本方法在进入用户态**之前**把上下文填为有效值 (`entry/user_stack/cr3` 取自权威
    /// `Process`, 段选择子与 rflags 复用 [`ProcessContext::set_user_mode`](crate::privileged::proc::types::ProcessContext::set_user_mode), 与
    /// `enter_user_asm` 载入的 0x1B/0x23/0x202 逐一对应), 恢复
    /// "可运行 ⇒ 上下文有效" 不变式, 使此后任意抢占 (含跨核 `load_balance` / IPI)
    /// 均能经调度器用户态出口正确进入用户态.
    ///
    /// `enter_user_asm` 快路径保持不变: 二者是同一状态的两个入口, 择一胜出结果
    /// 一致 (调度器侧亦执行 `set_kernel_stack` / `gdt_set_user_cr3` /
    /// `gdt_set_kernel_cr3`, 见 `Scheduler::schedule`).
    ///
    /// # Safety
    ///
    /// `proc` 必须为非空且指向 `USER_PROC_MANAGER` 持有的有效 `UserProcess` 分配;
    /// 在该分配被卸载释放前调用.
    pub unsafe fn init_first_entry_context(proc: *mut UserProcess) {
        if proc.is_null() {
            return;
        }
        // SAFETY: 入口 `# Safety` 段要求 proc 非空且指向 `USER_PROC_MANAGER` 持有的
        // 有效分配; 上方已判非空, 构造只包装指针、不解引用.
        let proc_ref = unsafe { UserProcRef::new_unchecked(proc) };
        let cr3 = proc_ref.load_cr3();
        let rip = proc_ref.entry();
        let rsp = proc_ref.load_user_stack();
        // 三者任一为 0 说明进程尚未装配完成, 保持原状由 `enter_user_asm` 路径报错.
        if cr3 == 0 || rip == 0 || rsp == 0 {
            return;
        }
        // SAFETY: proc 有效; context 为 Process 内的 Mutex<ProcessContext>.
        let mut ctx = unsafe { (*proc).process().context.lock() };
        ctx.set_user_mode();
        ctx.cr3 = cr3;
        ctx.rip = rip;
        ctx.rsp = rsp;
        // 首次进入不继承任何寄存器值 (与 enter_user_asm 清零 rax 后 iretq 对齐).
        ctx.rax = 0;
        ctx.extra_regs = [0; 8];
        // TM-2: aarch64 的 @136(fpu_pad) / @104(es) 需保存完整 TTBR0
        // （页表 PA | ASID），与 enter_user/scheduler 激活后的值一致.
        #[cfg(target_arch = "aarch64")]
        {
            ctx.fpu_pad = crate::privileged::mm::user_ttbr0_for_root(cr3);
            if let Some(view) = crate::privileged::mm::view_ttbr0_for_root(cr3) {
                ctx.es = view;
            }
        }
    }

    /// 切换到该进程的地址空间并进入 Ring 3 执行 (不返回)
    ///
    /// # Safety
    ///
    /// `proc` 必须为非空且指向 `USER_PROC_MANAGER` 持有的有效 `UserProcess`;
    /// 本函数正常路径不返回, 但已在 `<Self as UserProcManager>::enter` 内立即
    /// 切换执行流, 调用方需保证此刻该分配未被并发卸载.
    pub unsafe fn enter(&self, proc: *mut UserProcess) {
        crate::klog_boot_info!("[USER] enter() called with proc={:#X}", proc as u64);
        if proc.is_null() {
            crate::klog_boot_info!("[USER] enter() proc is null, returning");
            return;
        }

        // SAFETY: 入口 `# Safety` 段要求 proc 非空且指向 `USER_PROC_MANAGER` 持有的
        // 有效分配 (BTreeMap 中已存在); 上方已判非空.
        let proc_ref = unsafe { UserProcRef::new_unchecked(proc) };
        self.current.store(proc as u64, Ordering::SeqCst);
        proc_ref.store_state(2);

        let kstack = proc_ref.load_kernel_stack();
        let rip_val = proc_ref.entry();
        let rsp_initial = proc_ref.load_user_stack();
        let cr3 = proc_ref.load_cr3();
        // 首次进入用户态同样要装载 TLS 基址 (x86_64 由 enter_user_asm 在
        // `mov fs` 之后写 IA32_FS_BASE; aarch64 写 TPIDR_EL0).
        let tls_base = proc_ref.load_tls_base();

        // 调试日志: 追踪 kstack 值
        crate::klog_boot_info!(
            "[USER] enter: kstack={:#X} rip={:#X} rsp={:#X} cr3={:#X}",
            kstack,
            rip_val,
            rsp_initial,
            cr3
        );
        crate::privileged::cpu::arch::set_kernel_stack(kstack);

        // 更新 per-CPU 用户页表 CR3, 使 syscall/中断返回用户态时
        // 从 [gs:USER_PML4_OFF] 读取到正确的进程用户页表.
        // SAFETY: cr3 是当前进程的有效用户页表 PML4 物理地址;
        // 当前在调度器上下文, 独占访问 per-CPU 数据.
        #[cfg(target_arch = "x86_64")]
        unsafe {
            crate::privileged::arch::gdt::gdt_set_user_cr3(cr3);
            // K-1c: 入口内核根统一为全局 KERNEL_PML4；首次进入后若发生
            // syscall/中断，入口汇编从 gs:KERNEL_PML4_OFF 切到该全局根。
            crate::privileged::arch::gdt::gdt_set_kernel_cr3(
                crate::privileged::mm::get_kernel_pml4(),
            );
            // CR3 由 `enter_user_asm` 在构建 iretq 帧前直接切到用户页表; 此前
            // 仍运行在 boot 栈的高半区直射区别名上 (K-1e 起低半区恒等已退役,
            // 全局根只保留 AP trampoline 0x8000)。故不提前切用户根, 避免函数
            // 返回取指/压栈时落到用户页表未映射区.
        }
        // aarch64 无 per-CPU 用户页表 CR3 更新路径 (cr3 仅参与上方日志)
        #[cfg(not(target_arch = "x86_64"))]
        let _ = cr3;

        // B 批起不再把本任务内核栈顶页映射进用户页表: TSS.RSP0 固定指向
        // per-CPU entry stack, 用户态入口帧先落入口栈, 再由入口汇编搬到任务栈;
        // 用户出口在 per-CPU trampoline 栈重建 iretq 帧. 任务内核栈只经内核根
        // 可达, 不出现在用户页表中 (aarch64 同形态: 先切 TTBR1 再压帧).

        // 注意: 不再需要低地址恒等映射。
        // enter_user_asm 在切换 CR3 前已清除所有寄存器 (包括 RBP/RSP),
        // 切换后不会残留低地址引用。

        #[cfg(target_arch = "x86_64")]
        Self::self_check_code_page(cr3, rip_val);
        #[cfg(target_arch = "x86_64")]
        Self::self_check_stack_pages(proc_ref, cr3, kstack, rsp_initial);
        #[cfg(target_arch = "x86_64")]
        Self::self_check_enter_params(cr3, kstack, rip_val, rsp_initial);
        #[cfg(target_arch = "x86_64")]
        Self::self_check_syscall_msrs(cr3);
        #[cfg(target_arch = "x86_64")]
        Self::self_check_pte_walk(cr3, rip_val);

        crate::klog_boot_info!("[USER] SELF-CHECK: calling enter_user_asm...");

        crate::arch!(enter_user(
            crate::privileged::glue::usize_from_u64(rip_val),
            crate::privileged::glue::usize_from_u64(rsp_initial),
            0,
            cr3,
            kstack,
            tls_base
        ));
    }

    /// 进入用户态前自检: 用户代码页映射与 PTE 权限位 (调试日志, 仅 x86_64).
    #[cfg(target_arch = "x86_64")]
    fn self_check_code_page(cr3: u64, rip_val: u64) {
        // 检查用户代码页 (0x400000) — 含 PTE 权限位自检
        let code_page_virt = rip_val & !(PAGE_SIZE - 1);
        if let Some(phys) = crate::privileged::mm::Vmm::get_physical_in_pml4(
            cr3,
            crate::privileged::mm::VirtAddr(code_page_virt),
        ) {
            crate::klog_boot_info!(
                "[USER] SELF-CHECK: user_code virt={:#X} -> phys={:#X} ✓",
                code_page_virt,
                phys.0
            );
            // 检查 PTE 原始值: 验证 PRESENT/USER/NX 位
            if let Some(pte_raw) = crate::privileged::mm::VirtualMemoryManager::get_pte_value(
                cr3,
                crate::privileged::mm::VirtAddr(code_page_virt),
            ) {
                let present = (pte_raw & 0x001) != 0;
                let writable = (pte_raw & 0x002) != 0;
                let user = (pte_raw & 0x004) != 0;
                let nx = (pte_raw & (1u64 << 63)) != 0;
                crate::klog_boot_info!(
                    "[USER] SELF-CHECK: user_code PTE={:#018X} P={} W={} U={} NX={} (NX must be 0 for exec)",
                    pte_raw,
                    u8::from(present),
                    u8::from(writable),
                    u8::from(user),
                    u8::from(nx)
                );
                if nx {
                    crate::klog_boot_info!(
                        "[USER] SELF-CHECK: *** BUG: user_code page has NX=1! CPU cannot execute! ***"
                    );
                }
                if !user {
                    crate::klog_boot_info!(
                        "[USER] SELF-CHECK: *** BUG: user_code page has U=0! Ring 3 cannot access! ***"
                    );
                }
            } else {
                crate::klog_boot_info!(
                    "[USER] SELF-CHECK: user_code PTE: could not read (page table level missing)"
                );
            }
        } else {
            crate::klog_boot_info!(
                "[USER] SELF-CHECK: user_code virt={:#X} NOT MAPPED ✗",
                code_page_virt
            );
        }
    }

    /// 进入用户态前自检: 栈页 / guard 页 / RSP0 页映射 (调试日志, 仅 x86_64).
    #[cfg(target_arch = "x86_64")]
    fn self_check_stack_pages(proc_ref: UserProcRef, cr3: u64, kstack: u64, rsp_initial: u64) {
        // 检查用户栈页 (第一次压栈将访问 rsp - 8 所在页)
        let first_access_virt = (rsp_initial - 8) & !(PAGE_SIZE - 1);
        if let Some(phys) = crate::privileged::mm::Vmm::get_physical_in_pml4(
            cr3,
            crate::privileged::mm::VirtAddr(first_access_virt),
        ) {
            crate::klog_boot_info!(
                "[USER] SELF-CHECK: user_stack_first_access virt={:#X} (rsp-8={:#X}) -> phys={:#X} ✓",
                first_access_virt,
                rsp_initial - 8,
                phys.0
            );
        } else {
            crate::klog_boot_info!(
                "[USER] SELF-CHECK: user_stack_first_access virt={:#X} (rsp-8={:#X}) NOT MAPPED ✗",
                first_access_virt,
                rsp_initial - 8
            );
        }

        // 检查 guard page (应保持未映射)
        // 已映射栈页范围 = [stack_bottom, stack_bottom + USER_STACK_SIZE),
        // guard 页即其下方一页 (stack_bottom - USER_STACK_GUARD).
        // 注意: `initial_rsp` = 栈顶边界 - 8 (见 `create`), 即 rsp 恒落在栈顶
        // 已映射页内, 故不能以 "含 rsp 的页" 判定 guard —— 该判据恒报 unexpected.
        let guard_page = proc_ref
            .load_stack_bottom()
            .saturating_sub(USER_STACK_GUARD);
        if let Some(phys) = crate::privileged::mm::Vmm::get_physical_in_pml4(
            cr3,
            crate::privileged::mm::VirtAddr(guard_page),
        ) {
            crate::klog_boot_info!(
                "[USER] SELF-CHECK: user_stack_guard_page virt={:#X} -> phys={:#X} (unexpected: should be unmapped)",
                guard_page,
                phys.0
            );
        } else {
            crate::klog_boot_info!(
                "[USER] SELF-CHECK: user_stack_guard_page virt={:#X} NOT MAPPED (expected: guard page) ✓",
                guard_page
            );
        }

        // 检查任务内核栈顶页 **不在**用户页表 (B 批后的形状锁):
        // 入口帧先落 per-CPU entry stack, 任务栈只经内核根可达.
        let rsp0_check_virt = (kstack - 40) & !(PAGE_SIZE - 1);
        if let Some(phys) = crate::privileged::mm::Vmm::get_physical_in_pml4(
            cr3,
            crate::privileged::mm::VirtAddr(rsp0_check_virt),
        ) {
            crate::klog_boot_info!(
                "[USER] SELF-CHECK: rsp0_stack virt={:#X} -> phys={:#X} (unexpected: must not be in user page table)",
                rsp0_check_virt,
                phys.0
            );
        } else {
            crate::klog_boot_info!(
                "[USER] SELF-CHECK: rsp0_stack virt={:#X} NOT MAPPED (expected: task kernel stack stays out of user page table) ✓",
                rsp0_check_virt
            );
        }
    }

    /// 进入用户态前自检: 段选择子 / iretq 帧 / 代码页首字节 (调试日志, 仅 x86_64).
    #[cfg(target_arch = "x86_64")]
    fn self_check_enter_params(cr3: u64, kstack: u64, rip_val: u64, rsp_initial: u64) {
        crate::klog_boot_info!(
            "[USER] SELF-CHECK: entering user mode with rip={:#X} rsp={:#X} cr3={:#X}",
            rip_val,
            rsp_initial,
            cr3
        );

        // 扩展自检: 验证 GDT 段描述符
        // 用户代码段 CS = 0x23 (GDT_USER_CODE | 0x03)
        // 用户数据段 SS = 0x1B (GDT_USER_DATA | 0x03)
        crate::klog_boot_info!(
            "[USER] SELF-CHECK: GDT segments: CS={:#X} (expect 0x23) SS={:#X} (expect 0x1B)",
            GDT_USER_CODE | 0x03,
            GDT_USER_DATA | 0x03
        );

        // 扩展自检: 验证 iretq 帧参数
        // iretq 从栈上恢复: RIP, CS, RFLAGS, RSP, SS
        crate::klog_boot_info!(
            "[USER] SELF-CHECK: iretq frame: RIP={:#X} CS={:#X} RFLAGS={:#X} RSP={:#X} SS={:#X}",
            rip_val,
            GDT_USER_CODE | 0x03,
            0x202,
            rsp_initial,
            GDT_USER_DATA | 0x03
        );

        // 扩展自检: 验证内核栈指针
        crate::klog_boot_info!(
            "[USER] SELF-CHECK: kstack={:#X} (high-half, will be used as RSP0)",
            kstack
        );

        // 扩展自检: 验证用户代码页内容 (检查是否有有效指令)
        let code_page_virt = rip_val & !(PAGE_SIZE - 1);
        if let Some(phys) = crate::privileged::mm::Vmm::get_physical_in_pml4(
            cr3,
            crate::privileged::mm::VirtAddr(code_page_virt),
        ) {
            // 通过内核映射读取用户代码页内容
            let kernel_virt = crate::privileged::mm::phys_to_virt(phys.0);
            let code_ptr = kernel_virt as *const u8;
            // 读取前 16 字节作为指令样本
            let mut instr_sample = [0u8; 16];
            // SAFETY: code_ptr 指向已映射的物理页 (经 KERNEL_BASE 偏移后内核可访问), 读取 16 字节在页内。
            unsafe {
                for (i, slot) in instr_sample.iter_mut().enumerate() {
                    *slot = *code_ptr.add(i);
                }
            }
            crate::klog_boot_info!(
                "[USER] SELF-CHECK: user_code first 16 bytes: {:02X} {:02X} {:02X} {:02X} {:02X} {:02X} {:02X} {:02X} {:02X} {:02X} {:02X} {:02X} {:02X} {:02X} {:02X} {:02X}",
                instr_sample[0],
                instr_sample[1],
                instr_sample[2],
                instr_sample[3],
                instr_sample[4],
                instr_sample[5],
                instr_sample[6],
                instr_sample[7],
                instr_sample[8],
                instr_sample[9],
                instr_sample[10],
                instr_sample[11],
                instr_sample[12],
                instr_sample[13],
                instr_sample[14],
                instr_sample[15]
            );
        }
    }

    /// 自检 SYSCALL/SYSRET 相关 MSR 与 LSTAR 页映射 (调试日志, 仅 x86_64).
    #[cfg(target_arch = "x86_64")]
    fn self_check_syscall_msrs(cr3: u64) {
        const IA32_EFER: u32 = 0xC000_0080;
        const IA32_STAR: u32 = 0xC000_0081;
        const IA32_LSTAR: u32 = 0xC000_0082;
        const IA32_SFMASK: u32 = 0xC000_0084;
        const IA32_GS_BASE: u32 = 0xC000_0101;
        const IA32_KERNEL_GS_BASE: u32 = 0xC000_0102;

        // SAFETY: 仅读取 MSR, 无副作用, boot 阶段单线程
        unsafe {
            let efer = crate::privileged::cpu::msr::read_msr(IA32_EFER);
            let star = crate::privileged::cpu::msr::read_msr(IA32_STAR);
            let lstar = crate::privileged::cpu::msr::read_msr(IA32_LSTAR);
            let sfmask = crate::privileged::cpu::msr::read_msr(IA32_SFMASK);
            let gs_base = crate::privileged::cpu::msr::read_msr(IA32_GS_BASE);
            let kernel_gs_base = crate::privileged::cpu::msr::read_msr(IA32_KERNEL_GS_BASE);

            let sce = (efer & 1) != 0;
            crate::klog_boot_info!(
                "[USER] SELF-CHECK SYSCALL: EFER={:#x} SCE={} STAR={:#x} LSTAR={:#x} SFMASK={:#x}",
                efer,
                sce,
                star,
                lstar,
                sfmask
            );
            if !sce {
                crate::klog_boot_info!(
                    "[USER] SELF-CHECK: *** BUG: EFER.SCE=0! syscall instruction will #UD! ***"
                );
            }

            crate::klog_boot_info!(
                "[USER] SELF-CHECK GS (before enter_user_asm): IA32_GS_BASE={:#x} IA32_KERNEL_GS_BASE={:#x}",
                gs_base,
                kernel_gs_base
            );
            if gs_base == 0 && kernel_gs_base == 0 {
                crate::klog_boot_info!(
                    "[USER] SELF-CHECK: *** BUG: Both GS MSRs are 0! swapgs in enter_user_asm will produce GS_BASE=0, syscall_entry [gs:0] will access NULL → #PF → Triple Fault! ***"
                );
                crate::klog_boot_info!(
                    "[USER] SELF-CHECK: *** ROOT CAUSE: gdt_init write_msr may have been overwritten, or &gdt.syscall returns 0 ***"
                );
            }

            // 验证 LSTAR 页面在用户页表中映射且可执行
            let lstar_page = lstar & !(PAGE_SIZE - 1);
            if let Some(phys) = crate::privileged::mm::Vmm::get_physical_in_pml4(
                cr3,
                crate::privileged::mm::VirtAddr(lstar_page),
            ) {
                if let Some(pte_raw) = crate::privileged::mm::VirtualMemoryManager::get_pte_value(
                    cr3,
                    crate::privileged::mm::VirtAddr(lstar_page),
                ) {
                    let present = (pte_raw & 0x001) != 0;
                    let user = (pte_raw & 0x004) != 0;
                    let nx = (pte_raw & (1u64 << 63)) != 0;
                    crate::klog_boot_info!(
                        "[USER] SELF-CHECK LSTAR page: virt={:#x} -> phys={:#x} PTE={:#x} P={} U={} NX={}",
                        lstar_page,
                        phys.0,
                        pte_raw,
                        u8::from(present),
                        u8::from(user),
                        u8::from(nx)
                    );
                    // syscall 指令在取指之前已将 CPL 切换到 0,
                    // 因此 LSTAR 页面 U=0 是正确行为 (内核页面不需要 USER 位).
                    // 仅当 P=0 或 NX=1 时才是真正的 bug.
                    if !user {
                        crate::klog_boot_info!(
                            "[USER] SELF-CHECK LSTAR page U=0 (expected: syscall switches CPL→0 before instruction fetch)"
                        );
                    }
                    if nx {
                        crate::klog_boot_info!(
                            "[USER] SELF-CHECK: *** BUG: LSTAR page NX=1! syscall_entry cannot execute! ***"
                        );
                    }
                }
            } else {
                crate::klog_boot_info!(
                    "[USER] SELF-CHECK: *** BUG: LSTAR page {:#x} NOT MAPPED in user page table! syscall from Ring 3 will #PF! ***",
                    lstar_page
                );
            }
        }
    }

    /// 读取一个页表项 (volatile 只读, 物理页经 `KERNEL_BASE` 高半区映射).
    ///
    /// # Safety
    ///
    /// `table_phys` 必须是有效页表页的物理地址 (页对齐, 512 项), 且 `index < 512`.
    #[cfg(target_arch = "x86_64")]
    unsafe fn read_pt_entry(table_phys: u64, index: usize) -> u64 {
        // SAFETY: 入口 `# Safety` 段要求 table_phys 为有效页表页物理地址; 高半区
        // `KERNEL_BASE` 直接映射使其内核可读; index < 512 保证不越出该页.
        unsafe {
            let base = crate::privileged::mm::phys_to_virt(table_phys) as *const u64;
            base.add(index).read_volatile()
        }
    }

    /// 自检: 用户代码页页表路径的 PML4 级 (调试日志, 仅 x86_64).
    #[cfg(target_arch = "x86_64")]
    fn self_check_pte_walk(cr3: u64, vaddr: u64) {
        let pml4_idx = ((vaddr >> 39) & 0x1FF) as usize;
        let pdpt_idx = ((vaddr >> 30) & 0x1FF) as usize;
        let pd_idx = ((vaddr >> 21) & 0x1FF) as usize;
        let pt_slot_idx = ((vaddr >> 12) & 0x1FF) as usize;

        // SAFETY: cr3 是本进程有效用户页表 (PML4 物理地址); 只读单个页表项.
        let pml4e = unsafe { Self::read_pt_entry(cr3, pml4_idx) };
        let pml4e_present = (pml4e & 1) != 0;
        let pml4e_user = (pml4e & 4) != 0;
        let pml4e_frame = pml4e & 0x000F_FFFF_FFFF_F000;
        crate::klog_boot_info!(
            "[USER] SELF-CHECK PT-WALK user_code {:#x}: PML4E[{}]={:#x} P={} U={} frame={:#x}",
            vaddr,
            pml4_idx,
            pml4e,
            u8::from(pml4e_present),
            u8::from(pml4e_user),
            pml4e_frame
        );
        if pml4e_present && !pml4e_user {
            crate::klog_boot_info!(
                "[USER] SELF-CHECK: *** BUG: PML4E[{}] U=0! Ring 3 cannot traverse to PDPT! ***",
                pml4_idx
            );
        }
        if pml4e_present {
            // SAFETY: PML4E PRESENT, 其 frame 指向有效 PDPT 页.
            unsafe {
                Self::walk_pdpt_level(pml4e_frame, pdpt_idx, pd_idx, pt_slot_idx);
            }
        }
    }

    /// 自检: 页表路径的 PDPT 级 (调试日志, 仅 x86_64).
    ///
    /// # Safety
    ///
    /// `pdpt_phys` 必须是 `PRESENT` PML4E 的 frame (有效 PDPT 页物理地址).
    #[cfg(target_arch = "x86_64")]
    unsafe fn walk_pdpt_level(pdpt_phys: u64, pdpt_idx: usize, pd_idx: usize, pt_slot_idx: usize) {
        // SAFETY: 入口 `# Safety` 段要求 pdpt_phys 为 `PRESENT` PML4E 指向的 PDPT 页;
        // 只读单个页表项, 索引由 vaddr 位段给出 (< 512).
        let pdpte = unsafe { Self::read_pt_entry(pdpt_phys, pdpt_idx) };
        let pdpte_present = (pdpte & 1) != 0;
        let pdpte_user = (pdpte & 4) != 0;
        let pdpte_huge = (pdpte & 0x80) != 0;
        let pdpte_frame = pdpte & 0x000F_FFFF_FFFF_F000;
        crate::klog_boot_info!(
            "[USER] SELF-CHECK PT-WALK: PDPTE[{}]={:#x} P={} U={} HUGE={} frame={:#x}",
            pdpt_idx,
            pdpte,
            u8::from(pdpte_present),
            u8::from(pdpte_user),
            u8::from(pdpte_huge),
            pdpte_frame
        );
        if pdpte_present && !pdpte_user {
            crate::klog_boot_info!(
                "[USER] SELF-CHECK: *** BUG: PDPTE[{}] U=0! Ring 3 cannot traverse to PD! ***",
                pdpt_idx
            );
        }
        if pdpte_present && !pdpte_huge {
            // SAFETY: PDPTE PRESENT 且非 HUGE, 其 frame 指向有效 PD 页.
            unsafe {
                Self::walk_pd_level(pdpte_frame, pd_idx, pt_slot_idx);
            }
        }
    }

    /// 自检: 页表路径的 PD 级 (调试日志, 仅 x86_64).
    ///
    /// # Safety
    ///
    /// `pd_phys` 必须是 `PRESENT` 非 `HUGE` PDPTE 的 frame (有效 PD 页物理地址).
    #[cfg(target_arch = "x86_64")]
    unsafe fn walk_pd_level(pd_phys: u64, pd_idx: usize, pt_slot_idx: usize) {
        // SAFETY: 入口 `# Safety` 段要求 pd_phys 为 `PRESENT` 非 `HUGE` PDPTE 指向的
        // PD 页; 只读单个页表项, 索引由 vaddr 位段给出 (< 512).
        let pde = unsafe { Self::read_pt_entry(pd_phys, pd_idx) };
        let pde_present = (pde & 1) != 0;
        let pde_user = (pde & 4) != 0;
        let pde_huge = (pde & 0x80) != 0;
        let pde_frame = pde & 0x000F_FFFF_FFFF_F000;
        crate::klog_boot_info!(
            "[USER] SELF-CHECK PT-WALK: PDE[{}]={:#x} P={} U={} HUGE={} frame={:#x}",
            pd_idx,
            pde,
            u8::from(pde_present),
            u8::from(pde_user),
            u8::from(pde_huge),
            pde_frame
        );
        if pde_present && !pde_user {
            crate::klog_boot_info!(
                "[USER] SELF-CHECK: *** BUG: PDE[{}] U=0! Ring 3 cannot traverse to PT! ***",
                pd_idx
            );
        }
        if pde_present && !pde_huge {
            // SAFETY: PDE PRESENT 且非 HUGE, 其 frame 指向有效 PT 页.
            unsafe {
                Self::walk_pt_level(pde_frame, pt_slot_idx);
            }
        }
    }

    /// 自检: 页表路径的 PT 叶子级 (调试日志, 仅 x86_64).
    ///
    /// # Safety
    ///
    /// `pt_phys` 必须是 `PRESENT` 非 `HUGE` PDE 的 frame (有效 PT 页物理地址).
    #[cfg(target_arch = "x86_64")]
    unsafe fn walk_pt_level(pt_phys: u64, pt_slot_idx: usize) {
        // SAFETY: 入口 `# Safety` 段要求 pt_phys 为 `PRESENT` 非 `HUGE` PDE 指向的
        // PT 页; 只读单个页表项, 索引由 vaddr 位段给出 (< 512).
        let pte = unsafe { Self::read_pt_entry(pt_phys, pt_slot_idx) };
        let leaf_present = (pte & 1) != 0;
        let leaf_user = (pte & 4) != 0;
        let leaf_nx = (pte & (1u64 << 63)) != 0;
        let leaf_frame = pte & 0x000F_FFFF_FFFF_F000;
        crate::klog_boot_info!(
            "[USER] SELF-CHECK PT-WALK: PTE[{}]={:#x} P={} U={} NX={} frame={:#x}",
            pt_slot_idx,
            pte,
            u8::from(leaf_present),
            u8::from(leaf_user),
            u8::from(leaf_nx),
            leaf_frame
        );
        if leaf_present && !leaf_user {
            crate::klog_boot_info!(
                "[USER] SELF-CHECK: *** BUG: PTE[{}] U=0! Ring 3 cannot access this page! ***",
                pt_slot_idx
            );
        }
        if leaf_present && leaf_nx {
            crate::klog_boot_info!(
                "[USER] SELF-CHECK: *** BUG: PTE[{}] NX=1! Ring 3 cannot execute this page! ***",
                pt_slot_idx
            );
        }
    }

    /// 把一条 argv/envp 字符串从用户源复制到内核栈镜像缓冲.
    ///
    /// `len` 含 NUL; 源内容经 `copy_from_user` 逐页 pin 复制到 `stack` 的
    /// `dst_off` 处 (绝对地址, 由 `stack_base` 换算), 末尾补 NUL.
    /// 返回 `false` 表示源区间不可读或目标偏移越界.
    fn write_strvec_string(
        stack: &mut [u8],
        stack_base: usize,
        dst_off: usize,
        src: u64,
        len: usize,
    ) -> bool {
        if len == 0 {
            return true;
        }
        let Some(rel) = dst_off.checked_sub(stack_base) else {
            return false;
        };
        let Some(end) = rel.checked_add(len) else {
            return false;
        };
        let Some(dst) = stack.get_mut(rel..end) else {
            return false;
        };
        if len > 1 {
            let Ok(copied) =
                crate::privileged::mm::copy_user::copy_from_user(&mut dst[..len - 1], src, len - 1)
            else {
                return false;
            };
            if copied != len - 1 {
                return false;
            }
        }
        if let Some(last) = dst.last_mut() {
            *last = 0;
        }
        true
    }

    /// 把 u64 写入内核栈镜像缓冲的绝对偏移处.
    fn stack_write_u64(stack: &mut [u8], stack_base: usize, off: usize, v: u64) -> bool {
        let Some(rel) = off.checked_sub(stack_base) else {
            return false;
        };
        let Some(end) = rel.checked_add(8) else {
            return false;
        };
        let Some(dst) = stack.get_mut(rel..end) else {
            return false;
        };
        dst.copy_from_slice(&v.to_ne_bytes());
        true
    }

    /// 读取 argv/envp 指针数组与字符串长度.
    ///
    /// `base` 为用户指针数组首地址 (0 表示数组不存在); 槽位与字符串都经
    /// `copy_*_user` 按当前页表读取, 不直接解引用用户虚拟地址. 返回字符串区
    /// 总字节数 (含每串 NUL); 任一槽位/字符串非法时返回 `None`.
    fn load_strvec_meta(
        base: u64,
        count: usize,
        lens: &mut alloc::vec::Vec<usize>,
        srcs: &mut alloc::vec::Vec<u64>,
    ) -> Option<usize> {
        /// 单个 argv/envp 字符串的扫描上限 (Linux `MAX_ARG_STRLEN` = 32 页).
        const MAX_ARG_STRLEN: usize = 128 * 1024;

        if base == 0 {
            return Some(0);
        }
        let mut total = 0usize;
        for i in 0..count {
            let slot = base + (i as u64) * 8;
            let mut s = 0u64;
            // 指针数组槽位本身也是用户内存: 按当前页表复制出指针值.
            if !crate::privileged::userptr::read_struct_from_user(slot, &mut s) {
                return None;
            }
            srcs.push(s);
            if s == 0 {
                lens.push(1);
                total += 1;
                continue;
            }
            // 字符串内容经逐页 pin + 直射区别名扫描 NUL.
            let Ok(len) = crate::privileged::mm::copy_user::strlen_user(s, MAX_ARG_STRLEN) else {
                return None;
            };
            lens.push(len + 1);
            total += len + 1;
        }
        Some(total)
    }

    /// 把 auxv 类型/值与 `AT_EXECFN` / `AT_RANDOM` 的实际栈地址写入内核栈镜像.
    fn write_stack_auxv(
        stack: &mut [u8],
        stack_base: usize,
        auxv_start_off: usize,
        execfn: u64,
        platform: u64,
        random_off: usize,
        auxv: &[(u64, u64)],
    ) -> bool {
        for (i, (kind, value)) in auxv.iter().enumerate() {
            let actual = match *kind {
                raw::AT_EXECFN => execfn,
                raw::AT_PLATFORM => platform,
                raw::AT_RANDOM => random_off as u64,
                _ => *value,
            };
            if !Self::stack_write_u64(stack, stack_base, auxv_start_off + i * 16, *kind) {
                return false;
            }
            if !Self::stack_write_u64(stack, stack_base, auxv_start_off + i * 16 + 8, actual) {
                return false;
            }
        }
        true
    }

    /// 把 `AT_PLATFORM` 字符串复制到栈镜像.
    fn write_stack_platform(
        stack: &mut [u8],
        stack_base: usize,
        platform_off: usize,
        platform: &[u8],
    ) -> bool {
        let Some(rel) = platform_off.checked_sub(stack_base) else {
            return false;
        };
        let Some(dst) = stack.get_mut(rel..rel.saturating_add(platform.len())) else {
            return false;
        };
        dst.copy_from_slice(platform);
        true
    }

    /// 把派生出的 `AT_RANDOM` 16 字节写入栈镜像.
    fn write_stack_random(
        stack: &mut [u8],
        stack_base: usize,
        random_off: usize,
        stack_top: u64,
        cr3: u64,
    ) -> bool {
        let random = Self::stack_random_bytes(stack_top, random_off, cr3);
        let Some(random_rel) = random_off.checked_sub(stack_base) else {
            return false;
        };
        let Some(dst) = stack.get_mut(random_rel..random_rel + 16) else {
            return false;
        };
        dst.copy_from_slice(&random);
        true
    }

    /// 派生 `AT_RANDOM` 的 16 字节 (D3 口径: 栈址 / cr3 / 栈内地址).
    fn stack_random_bytes(stack_top: u64, random_off: usize, cr3: u64) -> [u8; 16] {
        let seed = stack_top
            ^ (random_off as u64).rotate_left(7)
            ^ cr3.rotate_left(29)
            ^ 0xA5A5_5A5A_1234_5678;
        let r0 = seed;
        let r1 = seed.rotate_left(17) ^ 0x5A5A_A5A5_8765_4321;
        let mut random = [0u8; 16];
        for (i, byte) in random.iter_mut().enumerate() {
            *byte = if i < 8 {
                r0.to_le_bytes()[i]
            } else {
                r1.to_le_bytes()[i - 8]
            };
        }
        random
    }

    /// 将 argc/argv/envp 写入指定用户页表内 `stack_top` 下方的栈区
    ///
    /// 返回设置后的新栈指针 (RSP); 0 表示栈空间不足或参数越界.
    ///
    /// # Safety
    ///
    /// - `argv` / `envp` 非空时必须指向至少 `arg_count` / `env_count` 个有效 C
    ///   字符串指针; 函数经 `copy_*_user` 按当前页表读取这些字符串, 故它们须
    ///   位于**当前仍在用**的地址空间.
    /// - `cr3` 必须是已建立的用户页表, 且 `stack_top` 所在页已映射.
    #[must_use]
    pub unsafe fn setup_user_stack_in_table(
        cr3: u64,
        stack_top: u64,
        argv: *const *const u8,
        arg_count: usize,
        envp: *const *const u8,
        env_count: usize,
        auxv: &[(u64, u64)],
    ) -> u64 {
        // 所需空间: arg_count(8) + argv 指针(8*(arg_count+1)) + envp 指针(8*(env_count+1)) + 字符串
        let (mut arg_lens, mut env_lens) = (alloc::vec::Vec::new(), alloc::vec::Vec::new());
        let (mut arg_srcs, mut env_srcs) = (alloc::vec::Vec::new(), alloc::vec::Vec::new());
        let Some(argv_bytes) =
            Self::load_strvec_meta(argv as u64, arg_count, &mut arg_lens, &mut arg_srcs)
        else {
            return 0;
        };
        let Some(envp_bytes) =
            Self::load_strvec_meta(envp as u64, env_count, &mut env_lens, &mut env_srcs)
        else {
            return 0;
        };
        let string_bytes = argv_bytes + envp_bytes;
        let platform = crate::privileged::cpu::platform_string();
        let ptr_count = 1 + (arg_count + 1) + (env_count + 1) + auxv.len() * 2;
        // AT_RANDOM 的 16 字节与 AT_PLATFORM 字符串也必须落在栈内.
        let total = ptr_count * 8 + string_bytes + platform.len() + 16;
        let total = (total + 15) & !15;

        // Linux 初始栈的 `%rsp` 在进程入口必须是 16 字节对齐；`create` 侧的
        // `initial_rsp` 为最后一次 push 预留了 8 字节，故这里以 16 字节向下取整，
        // 而不是直接用 `stack_top - total`。glibc `_dl_start` 的 `movaps` 会
        // 在 8 模 16 的栈上以 #GP(0) 失败（G0 首个实测缺口）。
        //
        // `stack_top` 即 `initial_rsp` (映射顶 - 8), 其下可写到栈映射底共
        // `USER_STACK_SIZE - 8` 字节; ASLR 只平移整个映射, 不改变可用深度.
        // 不可写成 `stack_top` 减去 `USER_STACK_TOP` 再加 `USER_STACK_SIZE`:
        // ASLR 偏移大于 `USER_STACK_SIZE - 8` 时该差值无符号下溢
        // (release overflow-checks 在 aarch64 首启即命中, R1-5 SEC-1).
        let stack_limit = USER_STACK_SIZE - 8;
        if total as u64 + 16 > stack_limit {
            return 0; // Stack overflow (含对齐余量)
        }
        let new_sp = (stack_top - total as u64) & !15u64;
        let stack_base = crate::privileged::glue::usize_from_u64(new_sp);
        // 先在纯内核缓冲里构造完整初始栈; 所有用户源读取完成后再一次性
        // pin 目标页并直射写入, 任一页 pin 失败都保持用户栈原样 (零半写).
        let mut stack = alloc::vec![0u8; total];
        // 写入 argc
        let arg_count_off = stack_base;
        let mut pos = arg_count_off + 8;
        // 跳过 argv 指针 (在字符串写完之后回填)
        let argv_start_off = pos;
        pos += (arg_count + 1) * 8;
        // 跳过 envp 指针
        let envp_start_off = pos;
        pos += (env_count + 1) * 8;
        // auxv 区: 每项 (type, value) 两个 u64
        let auxv_start_off = pos;
        pos += auxv.len() * 2 * 8;
        // 字符串区起始
        let strings_off = pos;
        let random_off = strings_off + string_bytes + platform.len();

        // Write argc
        if !Self::stack_write_u64(&mut stack, stack_base, arg_count_off, arg_count as u64) {
            return 0;
        }

        // 写入 argv 字符串与指针
        let mut str_off = strings_off;
        for i in 0..arg_count {
            let abs_addr = str_off as u64;
            if !Self::stack_write_u64(&mut stack, stack_base, argv_start_off + i * 8, abs_addr) {
                return 0;
            }

            if !argv.is_null() && (i < arg_count) {
                let src = arg_srcs.get(i).copied().unwrap_or(0);
                let l = arg_lens.get(i).copied().unwrap_or(0);
                if !Self::write_strvec_string(&mut stack, stack_base, str_off, src, l) {
                    return 0;
                }
                str_off += l;
            }
        }
        // argv 末尾 NULL 哨兵
        if !Self::stack_write_u64(&mut stack, stack_base, argv_start_off + arg_count * 8, 0u64) {
            return 0;
        }

        // 写入 envp 字符串与指针 (字符串区紧接 argv 字符串之后)
        let mut env_str_off = str_off;
        for i in 0..env_count {
            if !Self::stack_write_u64(
                &mut stack,
                stack_base,
                envp_start_off + i * 8,
                env_str_off as u64,
            ) {
                return 0;
            }

            if !envp.is_null() {
                let src = env_srcs.get(i).copied().unwrap_or(0);
                let l = env_lens.get(i).copied().unwrap_or(0);
                if !Self::write_strvec_string(&mut stack, stack_base, env_str_off, src, l) {
                    return 0;
                }
                env_str_off += l;
            }
        }
        // envp 末尾 NULL 哨兵
        if !Self::stack_write_u64(&mut stack, stack_base, envp_start_off + env_count * 8, 0u64) {
            return 0;
        }

        // 写入 AT_PLATFORM 字符串（含结尾 NUL）.
        let platform_off = random_off - platform.len();
        if !Self::write_stack_platform(&mut stack, stack_base, platform_off, platform) {
            return 0;
        }
        let execfn = if arg_count > 0 { strings_off as u64 } else { 0 };
        if !Self::write_stack_auxv(
            &mut stack,
            stack_base,
            auxv_start_off,
            execfn,
            platform_off as u64,
            random_off,
            auxv,
        ) {
            return 0;
        }

        // D3 先用 ASLR 栈址 / cr3 / AT_RANDOM 地址派生 16 字节；不在装载期
        // 调时钟或 canary CAS 熵池（x86 上实测会卡住 exec 探针）。D7 再接
        // getrandom/硬件熵源.
        if !Self::write_stack_random(&mut stack, stack_base, random_off, stack_top, cr3) {
            return 0;
        }

        // K-2: 目标页全部 pin 成功后才写, 失败路径零写入.
        if !raw::write_user_bytes_in_table(cr3, stack_base, &stack) {
            return 0;
        }

        new_sp
    }

    /// 将 argc/argv/envp 写入用户进程栈并更新镜像栈指针
    /// 返回设置后的新栈指针 (RSP)
    ///
    /// # Safety
    ///
    /// `proc` 必须是有效的 `UserProcess` 指针 (调用方在进程表锁保护期内读取).
    pub unsafe fn setup_user_stack(
        proc: *mut UserProcess,
        argv: *const *const u8,
        arg_count: usize,
        envp: *const *const u8,
        env_count: usize,
    ) -> u64 {
        if proc.is_null() {
            return 0;
        }

        // SAFETY: 入口 `# Safety` 段要求 proc 指向有效 `UserProcess`; 内部访问均经
        // UserProcRef 安全包装, 不直接解引用裸指针.
        let proc_ref = unsafe { UserProcRef::new_unchecked(proc) };
        let stack_top = proc_ref.load_user_stack();
        let cr3 = proc_ref.load_cr3();

        let auxv = raw::auxv_for(proc_ref);
        // SAFETY: argv/envp 由入口 `# Safety` 段约束; cr3 / stack_top 取自本进程镜像
        // 的原子字段 (load_cr3 / load_user_stack).
        let new_sp = unsafe {
            Self::setup_user_stack_in_table(cr3, stack_top, argv, arg_count, envp, env_count, &auxv)
        };

        if new_sp != 0 {
            proc_ref.store_user_stack(new_sp);
        }
        new_sp
    }

    /// 把 `PT_LOAD` 段的文件内容按页回填到本段已分配/复用的物理页.
    ///
    /// `allocated_pages[start_idx..]` 是本段的页帧, 页序与 vaddr 递增一致
    /// (页 0 对应 `phdr.p_vaddr`, 故页内偏移取 `p_vaddr & 0xFFF`).
    fn copy_segment_file_data(
        phdr: &ElfPhdr,
        elf_data: *const u8,
        allocated_pages: &[u64],
        start_idx: usize,
        num_pages: u64,
    ) {
        let file_offset_bytes = crate::privileged::glue::usize_from_u64(phdr.offset);
        let mut copied: u64 = 0;
        let first_page_offset = phdr.vaddr & 0xFFF;

        for j in 0..num_pages {
            if copied >= phdr.filesz {
                break;
            }
            let page_phys = allocated_pages[start_idx + crate::privileged::glue::usize_from_u64(j)];
            if page_phys == 0 {
                continue;
            }

            let off_in_page = if j == 0 { first_page_offset } else { 0 };
            let max_in_page = PAGE_SIZE - off_in_page;
            let remaining = phdr.filesz - copied;
            let chunk = if max_in_page < remaining {
                max_in_page
            } else {
                remaining
            };
            raw::elf_chunk_copy(
                page_phys,
                off_in_page,
                elf_data,
                file_offset_bytes + crate::privileged::glue::usize_from_u64(copied),
                chunk,
            );
            copied += chunk;
        }
    }

    /// 从内存中的 ELF 映像加载用户进程, 返回新 pid (失败为负值)
    ///
    /// 无 `PT_INTERP` 的静态映像走本入口；动态映像由 functions 层先读解释器，
    /// 再走 [`Self::load_elf_from_memory_with_interp`]。
    pub fn load_elf_from_memory(&self, elf_addr: usize, elf_size: u64, pwm: u64) -> i32 {
        self.load_elf_from_memory_with_interp(elf_addr, elf_size, 0, 0, pwm)
    }

    /// 校验 ELF 缓冲并读取文件头。
    ///
    /// # Safety
    /// `data` 必须指向至少 `size` 字节可读的缓冲；非空、长度与架构机器码由
    /// [`super::elf::verify::verify_elf`] 统一检查。
    unsafe fn verify_image(data: *const u8, size: u64) -> Option<(VerifyResult, ElfHeader)> {
        if data.is_null() || size < core::mem::size_of::<ElfHeader>() as u64 {
            return None;
        }
        // SAFETY: 调用方按本函数 `# Safety` 段保证 `data` 指向至少 `size` 字节可读缓冲.
        let verified = unsafe { super::elf::verify::verify_elf(data, size) }.ok()?;
        // SAFETY: verify_elf 已校验头部范围, 按值 `read_unaligned` 读取不要求对齐.
        let header = unsafe { data.cast::<ElfHeader>().read_unaligned() };
        Some((verified, header))
    }

    /// 校验装载请求的参数形状：主映像非空且足够大、解释器地址/长度成对。
    ///
    /// 返回 `Some(interp_present)` 表示可继续；任何畸形请求返回 `None`，由调用方
    /// 统一以负返回值拒绝。日志保留原有三种失败文案。
    fn validate_load_request(
        elf_addr: usize,
        elf_size: u64,
        interp_addr: usize,
        interp_size: u64,
    ) -> Option<bool> {
        crate::klog_boot_info!("[ELF] load_elf_from_memory: entry");
        if elf_addr == 0 || elf_size < core::mem::size_of::<ElfHeader>() as u64 {
            crate::klog_boot_info!("[ELF] load_elf_from_memory: null or too small");
            return None;
        }
        // D2: 解释器存在性必须成对给出；半对参数视为调用方装配错误，不猜测.
        if (interp_addr == 0) != (interp_size == 0) {
            crate::klog_boot_info!("[ELF] interp addr/size mismatch");
            return None;
        }
        let interp_present = interp_addr != 0;
        if interp_present && interp_size < core::mem::size_of::<ElfHeader>() as u64 {
            crate::klog_boot_info!("[ELF] interp null or too small");
            return None;
        }
        Some(interp_present)
    }

    /// 为即将装载的映像创建空进程壳（尚未映射任何段）。
    fn create_process_for_image(&self, entry: u64, pwm: u64) -> Option<*mut UserProcess> {
        let info = UserProcInfo {
            entry,
            name: [0; 64],
            code_size: 0,
            code_data: core::ptr::null(),
        };
        crate::klog_boot_info!("[ELF] calling self.create...");
        let proc = self.create(&info, pwm);
        if proc.is_some() {
            crate::klog_boot_info!("[ELF] self.create OK");
        } else {
            crate::klog_boot_info!("[ELF] self.create failed");
        }
        proc
    }

    /// 从内存中的主 ELF + 可选解释器 ELF 加载用户进程, 返回新 pid (失败为负值).
    ///
    /// Linux `execve` 的动态装载契约：主映像的 `PT_INTERP` 由 functions 层读出
    /// 并作为第二个 ELF 缓冲传入；本函数只负责双映像映射与入口选择，不解析
    /// `.dynsym` / `.rela`，也不修改主映像。
    ///
    /// `interp_addr == 0 && interp_size == 0` 表示静态映像；二者只给一个即拒绝。
    /// 主映像与解释器各自选 `load_bias`；解释器按 `ET_DYN` 装载到 `mmap` 区，
    /// 入口交给解释器。auxv / 初始栈属 D3，本入口暂只建立 argv/envp 可用的栈。
    ///
    /// # Panics
    /// 无；畸形解释器/主映像一律以负返回值失败。
    pub fn load_elf_from_memory_with_interp(
        &self,
        elf_addr: usize,
        elf_size: u64,
        interp_addr: usize,
        interp_size: u64,
        pwm: u64,
    ) -> i32 {
        let Some(interp_present) =
            Self::validate_load_request(elf_addr, elf_size, interp_addr, interp_size)
        else {
            return -1;
        };
        let (elf_data, interp_data) = (elf_addr as *const u8, interp_addr as *const u8);
        // P1-I-33: 委托给 elf::verify::verify_elf 单一来源, 避免解析方式不一致
        crate::klog_boot_info!("[ELF] calling verify_elf...");
        // SAFETY: 可读性由调用点按 doc 约定传入内核缓冲保证 (`Vec` / exec ELF 缓冲).
        let Some((verified, header)) = (unsafe { Self::verify_image(elf_data, elf_size) }) else {
            crate::klog_boot_info!("[ELF] verify_elf failed");
            return -1;
        };
        crate::klog_boot_info!("[ELF] verify_elf OK, entry={:#x}", verified.entry);

        let interp_meta = if interp_present {
            // SAFETY: 解释器缓冲由 functions 层读入并在本调用期间保持有效.
            let Some(meta) = (unsafe { Self::verify_image(interp_data, interp_size) }) else {
                crate::klog_boot_info!("[ELF] interp verify_elf failed");
                return -1;
            };
            Some(meta)
        } else {
            None
        };

        // PIE (ET_DYN) 支持: 主映像按 PIE 基址, 解释器按 mmap 区基址; ET_EXEC
        // 保持固定地址. 主/解释器偏移差远大于映像尺寸, 由 VMA 插入做最后拒绝.
        let load_bias: u64 = if verified.is_pie {
            crate::privileged::config::aslr_pie_base()
        } else {
            0
        };
        let interp_bias: u64 = interp_meta.as_ref().map_or(0, |(v, _)| {
            if v.is_pie {
                crate::privileged::config::aslr_mmap_base()
            } else {
                0
            }
        });
        let main_entry = verified.entry + load_bias;
        let entry = interp_meta
            .as_ref()
            .map_or(main_entry, |(v, _)| v.entry + interp_bias);
        // D3: `AT_PHDR` 必须从“包含 e_phoff 的 PT_LOAD”反推；e_phoff 本身不是 VA.
        // SAFETY: `elf_data` 已由 verify_elf 校验为至少 `elf_size` 字节可读；
        // 切片只用于只读解析，长度使用 64→usize 的位级助手，避免裸 `as` 截断.
        let main_elf = unsafe {
            core::slice::from_raw_parts(elf_data, crate::privileged::glue::usize_from_u64(elf_size))
        };
        let Some(proc) = self.create_process_for_image(entry, pwm) else {
            return -1;
        };

        // SAFETY: verify_elf 已通过校验, 后续 raw 指针访问 (header / phdr / 物理页) 集中此块
        unsafe {
            // SAFETY: proc 由 create 返回, 生命周期由 UserProcManager 管理。
            let proc_ref = UserProcRef::new_unchecked(proc);
            let cr3 = proc_ref.load_cr3();
            // D3: 把主/解释器静态事实挂在进程上；栈构造时只消费这些事实，
            // 不再回读已经被替换的 ELF 缓冲.
            proc_ref.store_elf_meta(
                super::elf::phdr_addr(main_elf, load_bias).unwrap_or(0),
                u64::from(header.phnum),
                u64::from(header.phentsize),
                main_entry,
                interp_bias,
            );

            // M2: 新地址空间从装载首日就带 `MmStruct`；VMA 描述由
            // `load_elf_segments` 按 PT_LOAD 同源建立，后续 mmap/mprotect/brk
            // 不再依赖“无 mm 裸页”旁路。
            let mut mm = alloc::boxed::Box::new(MmStruct::new());
            let interp_image =
                interp_meta.map(|(_, header)| (interp_data, interp_size, header, interp_bias));
            let Some((main_end, interp_end)) = Self::load_elf_images(
                elf_data,
                elf_size,
                &header,
                load_bias,
                interp_image,
                cr3,
                &mm,
            ) else {
                Self::discard_unrun_process(proc_ref);
                return -1;
            };
            mm.start_stack = crate::privileged::glue::usize_from_u64(proc_ref.load_user_stack());
            let mut mmap_base = crate::privileged::config::aslr_mmap_base();
            if interp_end > mmap_base {
                // 解释器占用了原 mmap 基址起始段；把后续 mmap 区抬到映像之后，
                // 避免动态链接器第一次 mmap 撞上自己.
                mmap_base = interp_end.saturating_add(PAGE_SIZE);
            }
            mm.mmap_base = crate::privileged::glue::usize_from_u64(mmap_base);
            // brk 只跟主映像走；解释器在 mmap 区，不应把堆顶抬到 0x7fff...
            mm.start_brk.store(
                crate::privileged::glue::usize_from_u64(main_end),
                Ordering::SeqCst,
            );
            mm.brk.store(
                crate::privileged::glue::usize_from_u64(main_end),
                Ordering::SeqCst,
            );
            // M2/M5: 指针所有权移交 `Process::mm`（ref_count = 1 的创建者引用）；
            // 该进程退出或 exec 换表时经 `mm_release` 注销，fork/clone 继承方
            // 另登记引用，最后一个持有者归零时回收 VMA 容器。
            proc_ref.store_mm(alloc::boxed::Box::into_raw(mm));

            proc_ref.set_entry(entry);

            proc_ref.pid().cast_signed()
        }
    }

    /// 装载主映像与可选解释器并映射 VDSO，返回 `(主映像末页, 解释器末页)`.
    ///
    /// 两段共用调用方新建的 `mm`；任一段或 VDSO 映射失败都返回 `None`，由唯一
    /// 调用点统一走 `discard_unrun_process` 回滚，避免多路径出现两套归还顺序.
    ///
    /// # Safety
    /// - 两个 ELF 指针均须指向已通过 `verify_elf` 的可读缓冲
    /// - `cr3` 必须是本进程的有效用户页表
    unsafe fn load_elf_images(
        elf_data: *const u8,
        elf_size: u64,
        header: &ElfHeader,
        load_bias: u64,
        interp: Option<(*const u8, u64, ElfHeader, u64)>,
        cr3: u64,
        mm: &MmStruct,
    ) -> Option<(u64, u64)> {
        // SAFETY: 调用方已按本函数 `# Safety` 段保证两个 ELF 缓冲可读且
        // 已通过 verify_elf；load_elf_segments 只读 ELF 并写入 cr3 对应的用户页.
        let main_end =
            unsafe { Self::load_elf_segments(elf_data, elf_size, header, load_bias, cr3, mm) }?;
        let interp_end = match interp {
            // SAFETY: 同上；解释器 header 来自同一 verify_elf 校验的缓冲.
            Some((data, size, header, bias)) => {
                // SAFETY: 同上；解释器 header 来自同一 verify_elf 校验的缓冲.
                unsafe { Self::load_elf_segments(data, size, &header, bias, cr3, mm) }?
            }
            None => 0,
        };
        if !crate::privileged::mm::vdso::map_into(cr3, mm) {
            return None;
        }
        Some((main_end, interp_end))
    }

    /// 装载 ELF 的 `PT_LOAD` 段: 逐页分配 (或复用) 用户页并复制文件数据.
    ///
    /// # Safety
    ///
    /// - `elf_data` 必须指向一个已通过 [`super::elf::verify::verify_elf`] 校验的 ELF
    ///   映像, 且区间 `[elf_data, elf_data + elf_size)` 在调用期可读.
    /// - `cr3` 必须是新建进程的有效用户页表 (PML4 物理地址).
    unsafe fn load_elf_segments(
        elf_data: *const u8,
        elf_size: u64,
        header: &ElfHeader,
        load_bias: u64,
        cr3: u64,
        mm: &MmStruct,
    ) -> Option<u64> {
        // P1-I-32 修复: 改用栈上局部数组, 消除 RacyCell 静态分配器在 SMP 下
        // 多核 execve 并发的数据竞争. 8KB 临时缓冲 (1024×u64) 在调用方栈上
        // 分配. launch_first_user_process 路径运行在 boot 栈 (128KB) 上,
        // 剩余空间充足; 退出函数后自动释放, 无锁.
        // 仍按 phnum>256 截断保护, 单 PT_LOAD 段最大 1024 页.
        let mut allocated_pages = [0u64; 1024];
        let allocated_pages: &mut [u64] = &mut allocated_pages;
        let mut page_count: usize = 0;

        let phnum = header.phnum as usize;
        if phnum > 256 {
            return None;
        }

        let mut max_vaddr: u64 = 0;

        for i in 0..phnum {
            let phdr_size = core::mem::size_of::<ElfPhdr>() as u64;
            let phdr_offset = header.phoff + (i as u64) * u64::from(header.phentsize);
            if phdr_offset + phdr_size > elf_size {
                return None;
            }
            // SAFETY: `# Safety` 段要求 elf_data 区间为已校验的 ELF 映像; 上方已拦截
            // phdr 表越界, 故该偏移处的程序头读取仍在区间内.
            let phdr = unsafe {
                (elf_data.add(crate::privileged::glue::usize_from_u64(phdr_offset)))
                    .cast::<ElfPhdr>()
                    .read_unaligned()
            };

            if phdr.ty != PT_LOAD {
                continue;
            }

            let vaddr_start = (phdr.vaddr + load_bias) & !(PAGE_SIZE - 1);

            // 零长度段不建 VMA，也不占页；PT_LOAD 的 memsz 为 0 没有可映射对象.
            if phdr.memsz == 0 {
                continue;
            }

            // D-1: 与 `elf::elf_load_segment` 同一下界判据 — 低于用户 VA 下界
            // (恒为 USER_CODE_BASE, 见 `mm::user_va_lower_bound`) 的段落
            // 不进规范用户布局, 装载期 fail-closed 拒绝.
            if vaddr_start < crate::privileged::mm::user_va_lower_bound() {
                return None;
            }

            let vaddr_end =
                (phdr.vaddr + phdr.memsz + load_bias + (PAGE_SIZE - 1)) & !(PAGE_SIZE - 1);
            let num_pages = (vaddr_end - vaddr_start) / PAGE_SIZE;

            let executable = phdr.flags & 0x01 != 0;
            let writable = phdr.flags & 0x02 != 0;
            let mut vma_flags = PageFlags::PRESENT | PageFlags::USER;
            if writable {
                vma_flags |= PageFlags::WRITABLE;
            }
            if !executable {
                vma_flags |= PageFlags::NX;
            }

            for j in 0..num_pages {
                let vaddr = vaddr_start + j * PAGE_SIZE;

                let flags = vma_flags.bits();

                // 在 aarch64 上, L2_DEVICE 中的 2MB BLOCK 描述符
                // 会让 vmm_get_physical_in_table 对未映射的用户地址
                // 返回非零. 跳过复用检查, 一律分配.
                #[cfg(target_arch = "aarch64")]
                let existing_phys: u64 = 0;
                #[cfg(not(target_arch = "aarch64"))]
                let existing_phys = raw::virt_to_phys(cr3, vaddr);

                if existing_phys == 0 {
                    let page = raw::alloc_zeroed_user_page(cr3, vaddr, flags);
                    if page.is_null() {
                        // 失败回滚: 已分配的页**不在此逐个归还**. 它们已由
                        // `alloc_zeroed_user_page` 映射进 cr3, 所有权属地址空间;
                        // `allocated_pages` 里还混有复用的既有页 (`existing_phys`),
                        // 逐个 free 会把别人在用的帧抽走. 真正的释放路径是调用方
                        // 的 `discard_unrun_process` —— 它把状态标为 `Zombie` 后
                        // 经权威销毁单源走到 `destroy_user_page_table` 的 USER leaf 处理.
                        return None;
                    }
                    if page_count < 1024 {
                        allocated_pages[page_count] = page as u64;
                        page_count += 1;
                    }
                } else {
                    // 复用现有页, 记录下来
                    if page_count < 1024 {
                        allocated_pages[page_count] = existing_phys;
                        page_count += 1;
                    }
                }
            }

            if phdr.filesz > 0 {
                let start_idx = page_count.saturating_sub(num_pages as usize);
                Self::copy_segment_file_data(
                    &phdr,
                    elf_data,
                    allocated_pages,
                    start_idx,
                    num_pages,
                );
            }

            // M2: PT_LOAD 与 VMA 同源建立；页表里已有的页不再由 #PF 首次创建，
            // 但 mprotect/RELRO/brk/munmap 必须以 VMA 为权威描述。
            mm.insert_vma(Vma::new(
                crate::privileged::glue::usize_from_u64(vaddr_start),
                crate::privileged::glue::usize_from_u64(vaddr_end),
                vma_flags,
                VmaType::Anonymous,
            ))
            .ok()?;
            if vaddr_end > max_vaddr {
                max_vaddr = vaddr_end;
            }
        }

        if max_vaddr == 0 {
            return None;
        }
        Some(max_vaddr)
    }

    /// 返回当前正在运行的 `UserProcess` 裸指针 (未设置时为 `None`)
    pub fn get_current(&self) -> Option<*mut UserProcess> {
        let current = self.current.load(Ordering::SeqCst);
        if current != 0 {
            Some(current as *mut UserProcess)
        } else {
            None
        }
    }

    /// 设置当前运行的 `UserProcess` (`None` 表示清空)
    pub fn set_current(&self, proc: Option<*mut UserProcess>) {
        if let Some(p) = proc {
            self.current.store(p as u64, Ordering::SeqCst);
        } else {
            self.current.store(0, Ordering::SeqCst);
        }
    }
}

/// 全局用户进程管理器单例
pub static USER_PROC_MANAGER: UserProcManager = UserProcManager::new();

/// 用户进程子系统初始化入口 — 初始化全局 [`USER_PROC_MANAGER`] 并注册 memlock 限制查询回调。
pub fn init() {
    UserProcManager::init();

    // 注册 memlock 限制查询回调, 解耦 mm→proc 依赖
    // SAFETY: get_memlock_limit 是 'static 函数指针, 在内核运行期间始终有效.
    unsafe {
        crate::privileged::rlimit_query::register_memlock_limit(
            crate::privileged::proc::get_memlock_limit,
        );
    }
}

/// 分配一个新的 PID（供 `sys_fork` 使用）
// SAFETY: FFI 导出函数，通过 C ABI 与外部代码互操作
#[unsafe(no_mangle)]
pub extern "C" fn proc_alloc_pid() -> u32 {
    PROCESS_TABLE.allocate_pid().unwrap_or(0)
}

/// 按指定 PID 分配位图槽位（供 clone3 `set_tid` 使用）；失败返回 0。
// SAFETY: FFI 导出函数，通过 C ABI 与外部代码互操作
#[unsafe(no_mangle)]
pub extern "C" fn proc_alloc_pid_at(pid: u32) -> u32 {
    PROCESS_TABLE.allocate_pid_at(pid).unwrap_or(0)
}

/// 克隆父进程的 `UserProcess` 给子进程（供 `sys_fork` 使用）
/// 子进程的 CR3 和内核栈已在 `sys_fork` 中分配好，此处仅创建 `UserProcess` 记录
///
/// K-06: 父进程是 `CLONE_THREAD` 线程时自身没有镜像; fork 的子进程与父线程
/// 共享同一用户映像, 故以同组组长的镜像为继承源 (组长 TCB 在整组收割前始终
/// 留在进程表中, 镜像与之同寿命). 两处都取不到时返回 -1, 由调用方 fail-closed.
// SAFETY: FFI 导出函数，通过 C ABI 与外部代码互操作
#[unsafe(no_mangle)]
pub extern "C" fn user_proc_clone(parent_pid: u32, child_pid: u32) -> i32 {
    let parent_proc = USER_PROC_MANAGER.get(parent_pid).or_else(|| {
        let tgid = PROCESS_TABLE.with_process(parent_pid, |p| p.group().tgid())?;
        USER_PROC_MANAGER.get(tgid)
    });
    let Some(parent_proc) = parent_proc else {
        return -1;
    };

    let child_kernel_proc = match PROCESS_TABLE.get(child_pid) {
        Some(p) => match NonNull::new(p) {
            Some(nn) => nn,
            None => return -1,
        },
        None => return -1,
    };

    // SAFETY: parent_proc / child_kernel_proc 均来自管理器, 有效。
    unsafe {
        let parent_ref = UserProcRef::new_unchecked(parent_proc);
        // ✅ 关联权威 child_kernel_proc 句柄, 建立 UserProcess→Process 反向引用.
        let child_up = raw::alloc_user_process(child_kernel_proc).unwrap_or_default();
        if child_up.is_null() {
            return -1;
        }
        let child_ref = UserProcRef::new_unchecked(child_up);

        // 通过 UserProcRef 设置字段 (委托到 Process)
        child_ref.set_pid(child_pid);
        child_ref.store_pwm(parent_ref.load_pwm());
        child_ref.store_cr3((*child_kernel_proc.as_ptr()).cr3.load(Ordering::SeqCst));
        child_ref.store_kernel_stack(
            (*child_kernel_proc.as_ptr())
                .kernel_stack
                .load(Ordering::SeqCst),
        );
        child_ref.store_user_stack(parent_ref.load_user_stack());
        child_ref.store_stack_bottom(parent_ref.load_stack_bottom());
        child_ref.set_entry(parent_ref.entry());
        child_ref.store_state(1);
        child_ref.set_create_time(crate::privileged::timer::get_ticks());

        USER_PROC_MANAGER.processes.lock().insert(
            child_pid,
            if let Some(nn) = NonNull::new(child_up) {
                nn
            } else {
                klog_error!("user_proc_clone: 子进程指针为空");
                return -1;
            },
        );
    }

    0
}

/// 按缺页地址尝试向下扩展用户栈 — 若 `fault_addr` 落在可扩展区间内, 则映射其所在页。
///
/// 返回是否成功扩展; 地址已越过栈顶、低于扩展下限或当前无进程时返回 `false`。
pub fn try_expand_user_stack(fault_addr: u64) -> bool {
    if fault_addr >= USER_STACK_TOP {
        return false;
    }
    if fault_addr < USER_STACK_EXPAND_LIMIT {
        return false;
    }

    let Some(proc) = USER_PROC_MANAGER.get_current() else {
        return false;
    };

    // SAFETY: proc 由管理器返回, 有效。
    let proc_ref = unsafe { UserProcRef::new_unchecked(proc) };
    let stack_bottom = proc_ref.load_stack_bottom();
    if fault_addr >= stack_bottom {
        return false;
    }

    let cr3 = proc_ref.load_cr3();
    if cr3 == 0 {
        return false;
    }

    let page_addr = fault_addr & !(PAGE_SIZE - 1);
    let pages_needed = (stack_bottom - page_addr) / PAGE_SIZE;

    for i in 0..pages_needed {
        let vaddr = page_addr + i * PAGE_SIZE;
        if vaddr >= stack_bottom {
            break;
        }

        if raw::virt_to_phys(cr3, vaddr) != 0 {
            continue;
        }

        let new_page = raw::alloc_zeroed_user_page(
            cr3,
            vaddr,
            (PageFlags::PRESENT | PageFlags::WRITABLE | PageFlags::USER).bits(),
        );
        if new_page.is_null() {
            return false;
        }
    }

    proc_ref.store_stack_bottom(page_addr);
    true
}
