pub mod api;
pub mod dispatch;
/// T-03: 系统调用分发决策 trait
pub mod dispatch_trait;
pub mod epoll;
pub mod futex;
pub mod madvise_mlock;
/// poll/ppoll 等待登记 — 对象级唤醒源共享表 (timerfd token / fd 事件)
pub mod poll_wait;
pub mod timerfd;
/// 可中断等待的统一次序 (poll/ppoll 与 epoll_wait 共用)
pub mod wait_core;

/// Syscall 模块 — `Edgine` 原生系统调用分发
///
/// 编号空间 (DECISION-037, 2026-11-24 T7 统一 Linux ABI):
///   0-499            : Linux 公开编号 (按各架构 Linux UAPI 使用; 0-466 已分配)
///   `0x4000_0000` 起 : EG/SGEG 私有 (旧 400-899 整体平移, 含 aarch64 遗留兼容段)
///
/// 内核直接使用目标架构原生 Linux 编号: `types.rs` 从 `edgine-abi::linux_syscall`
/// 按 `cfg(target_arch)` 导出本架构常量, aarch64 入口原样透传 `x8`. 私有号双架构
/// 同号, 不再占用任何 Linux 公开号.
///
/// # 双层分发契约 (B09-18, docs/plan/archive/syscall-dispatch-cleanup.md)
///
/// 调用链: 中断入口 → functions 策略分发 (优先) → 返回 ENOSYS 时 privileged 回退层兜底.
///
/// - **回退层内容限定**: 仅允许 "框架机制资源 (EG_*) + 未迁移项 (SYS_*/SGEG/FB) + ENOSYS 哨兵",
///   **禁止新增与 functions 重叠的真实实现分支** (重叠分支 = functions 优先命中下的死代码).
/// - **新 syscall 归属规范**: Linux 标准编号 (`SYS_*`) → 实现在 functions;
///   EG 独有编号 (`EG_*`) 按"机制资源 / 处理策略"二分归属:
///   框架持有的机制资源 (页表 / 中断 / 上下文 / 硬件原语) 留 privileged 回退层;
///   仅做参数校验 + 编排的处理策略 (可 0-unsafe 且不直接调用 privileged 内部机制) 迁 functions.
/// - 编号常量唯一定义于 `types.rs` (B09-17 归位), 禁止在其他文件重复定义.
// 公共接口 re-export — 避免跨子系统直接访问内部子模块
pub use epoll::{EPOLLERR, EPOLLHUP, EPOLLIN, EPOLLOUT, EPOLLRDHUP, epoll_pwake};
// timerfd per-context 机制 — 供 functions 侧 `TimerFdFile` 对象消费;
// HrTimer 与回调留在 privileged, 对象生命周期由 `Arc<TimerFdContext>` 承担.
pub use timerfd::{SetTimeError, TakeExpiry, TimerFdContext, TimerTime};
pub use types::Errno;
pub use types::*;

// dispatch_trait 公共接口 re-export - T-03 策略-机制分离
pub use dispatch_trait::{
    FallbackSyscallDispatch, SyscallDispatch, current_syscall_dispatch, register_syscall_dispatch,
};
pub mod types;

pub use dispatch::*;

/// 校验单个用户态指针是否落在用户可访问地址范围内.
#[must_use]
pub fn validate_user_ptr(ptr: u64) -> bool {
    crate::privileged::userptr::validate_user_ptr(ptr)
}

/// 校验用户态缓冲区 (基址 + 长度) 是否完整落在用户可访问地址范围内.
#[must_use]
pub fn validate_user_buf(ptr: u64, len: u64) -> bool {
    crate::privileged::userptr::validate_user_buf(ptr, len)
}

// SAFETY: FFI 导出函数，通过 C ABI 与外部代码互操作
#[unsafe(no_mangle)]
///
/// # Safety
///
/// 调用者处于内核上下文. `ptr` 是已校验的用户态指针.
pub unsafe extern "C" fn syscall_init() {
    // SAFETY: klog_write 是 C-ABI 日志函数；byte string literal 是 'static
    // 字节切片，传递给 C 时按指针 + 长度使用。
    unsafe {
        crate::privileged::klog::klog_write(
            1,
            7,
            core::ptr::null(),
            core::ptr::null(),
            0,
            b"POSIX syscall subsystem ready".as_ptr(),
        );
    }

    // 注册 epoll 的 fd 关闭通知回调, 解耦 fs→syscall 依赖
    // SAFETY: epoll_pwake 是 'static 函数指针, 在内核运行期间始终有效.
    unsafe {
        crate::privileged::fd_notify::register_pwake(
            crate::privileged::syscall::epoll::epoll_pwake,
        );
    }
    // 第二唤醒槽: poll 等待者 (同进程按 fd 匹配). 与 epoll 并列, 互不覆盖.
    // SAFETY: poll_fd_event 是 'static 函数指针, 在内核运行期间始终有效.
    unsafe {
        crate::privileged::fd_notify::register_pwake_secondary(
            crate::privileged::syscall::poll_wait::poll_fd_event,
        );
    }
}

// ============================================================================
// raw 子模块 — 集中所有 unsafe 操作与 FFI 声明
// ============================================================================
//
// 设计目的：
// 1. 隔离 unsafe 到单一文件作用域，降低 sys_* 业务函数的认知负载
// 2. 复用 functions/sgeg、functions/freg 的"raw 子模块"模式
// 3. 为 Phase 2.5.1 的 60+ unsafe 函数提供统一的 SAFETY 注释入口
//
// 调用契约：
// - 所有 read_* / write_* 函数均要求调用方先调用 check_user_ptr 或
//   check_user_buf 完成边界校验；否则会触发 UAF/越界写。
// - 所有 FFI 包装函数 (sm_*_call、read_keyboard_byte 等) 假定在中断
//   上下文中调用，不可在持锁睡眠上下文中调用。
// ============================================================================

/// 特权态原始访问接口: 集中 syscall 侧的全部 unsafe FFI 声明与用户内存读写原语.
pub mod raw {
    // ============= 集中 FFI 声明 =============
    // SAFETY: C ABI 互操作，函数签名与外部代码约定一致
    unsafe extern "C" {
        // 时间
        fn timer_get_ticks() -> u64;
        // smoltcp 网络栈 — 已迁移到 net_socket.rs 路径
        // 链接器符号声明按"符号存在性"门控: `_kernel_start` / `_kernel_end` 由
        // x86_64.ld 与 aarch64.ld 共同定义 (kernel_test 镜像同源链接), 唯一不存在
        // 该符号的构建是 host-test (无 ld 脚本产物), 故仅排除该维; 与 `stack_bottom`
        // (仅 not(host-test)) / `KERNEL_ROOT_SAVE_ASM` (arch 项编码"只此架构存在") 同构.
        // host 守卫不受影响: 引用点函数体内为 host 分叉, host 侧不引用该符号,
        // 误引用即编译期 E0425. 未被引用的维 (kernel_test / aarch64) 声明不产生 lint
        // 告警, 也不产生符号引用 (实测 audit quick 四维全绿). 块内 timer_get_ticks 不受影响.
        #[cfg(not(feature = "host-test"))]
        static _kernel_start: u8;
        #[cfg(not(feature = "host-test"))]
        static _kernel_end: u8;
    }

    // x86_64 专属: 键盘 — kernel_test 模式下不接触真实硬件
    #[cfg(all(target_arch = "x86_64", not(feature = "kernel_test")))]
    // SAFETY: C ABI 互操作，函数签名与外部代码约定一致
    unsafe extern "C" {
        fn keyboard_has_data() -> bool;
        fn keyboard_get_char() -> i32;
    }

    // ============= 用户指针校验（safe 包装） =============

    /// 校验单个用户指针是否在合法范围 [1, `USER_ADDR_MAX`)
    #[must_use]
    pub fn check_user_ptr(ptr: u64) -> bool {
        super::validate_user_ptr(ptr)
    }

    /// 校验用户缓冲区 [ptr, ptr+len) 是否完全在用户空间
    #[must_use]
    pub fn check_user_buf(ptr: u64, len: u64) -> bool {
        crate::privileged::userptr::validate_user_buf(ptr, len)
    }

    // ============= 用户态读写助手（I4 安全代理，自带完整判据） =============
    //
    // 下列助手是该模块内用户内存访问的**单一入口**: 每个函数自行执行
    // `userptr::validate_*` 判据后经 `copy_from_user` / `copy_to_user`
    // (逐页翻译 + 直射区别名) 访问, 调用方无需 (也不应) 重复校验.
    // 内核路径不再解引用用户 VA, 也不依赖 kview 的用户镜像 (批次 8);
    // host 构建无页表模型, 保留宿主 memcpy 语义 (只锁判据面).

    /// 经页表遍历把用户区间读入内核缓冲 (host 构建为宿主 memcpy).
    fn read_user_bytes(ptr: u64, buf: &mut [u8]) -> bool {
        #[cfg(feature = "host-test")]
        {
            // SAFETY: host 测试无页表模型, 按字节 memcpy 自宿主内存
            // (区间判据已由各助手在进入前给出).
            unsafe {
                core::ptr::copy_nonoverlapping(ptr as *const u8, buf.as_mut_ptr(), buf.len());
            }
            true
        }
        #[cfg(not(feature = "host-test"))]
        {
            crate::privileged::mm::copy_user::copy_from_user(buf, ptr, buf.len()).is_ok()
        }
    }

    /// 经页表遍历把内核缓冲写入用户区间 (host 构建为宿主 memcpy).
    fn write_user_bytes(ptr: u64, bytes: &[u8]) -> bool {
        #[cfg(feature = "host-test")]
        {
            // SAFETY: host 测试无页表模型, 按字节 memcpy 到宿主内存
            // (区间判据已由各助手在进入前给出).
            unsafe {
                core::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr as *mut u8, bytes.len());
            }
            true
        }
        #[cfg(not(feature = "host-test"))]
        {
            crate::privileged::mm::copy_user::copy_to_user(ptr, bytes, bytes.len()).is_ok()
        }
    }

    /// 读一个 u64 用户值; 判据不满足 (NULL/越界/回绕/未映射/未对齐) 返回 `None`.
    ///
    /// 入参是用户地址数值 (非裸指针): 判据通过前不做任何用户内存访问.
    #[must_use]
    pub fn read_u64(ptr: u64) -> Option<u64> {
        if !crate::privileged::userptr::validate_user_aligned::<u64>(ptr) {
            return None;
        }
        let mut buf = [0u8; 8];
        if read_user_bytes(ptr, &mut buf) {
            Some(u64::from_ne_bytes(buf))
        } else {
            None
        }
    }

    /// 写一个 u64 到用户地址; 判据不满足返回 `false` 且不写入.
    #[must_use]
    pub fn write_u64(ptr: u64, val: u64) -> bool {
        if !crate::privileged::userptr::validate_user_writable_aligned::<u64>(ptr) {
            return false;
        }
        write_user_bytes(ptr, &val.to_ne_bytes())
    }

    /// 写两个 u64 到用户地址 (用于 rlimit cur/max); 判据不满足返回 `false`.
    #[must_use]
    pub fn write_u64_pair(ptr: u64, cur: u64, max: u64) -> bool {
        if !ptr.is_multiple_of(core::mem::align_of::<u64>() as u64)
            || !crate::privileged::userptr::validate_user_writable(ptr, 16)
        {
            return false;
        }
        let mut buf = [0u8; 16];
        buf[..8].copy_from_slice(&cur.to_ne_bytes());
        buf[8..].copy_from_slice(&max.to_ne_bytes());
        write_user_bytes(ptr, &buf)
    }

    /// 复制结构体到用户地址（repr(C) 类型）; 判据不满足返回 `false`.
    pub fn write_struct<T: Copy>(dst: u64, src: &T) -> bool {
        let size = core::mem::size_of::<T>();
        let align = core::mem::align_of::<T>() as u64;
        if !dst.is_multiple_of(align) {
            return false;
        }
        #[cfg(feature = "host-test")]
        {
            // host 侧无页表硬件模型: 沿用区间/对齐判据, 不进入按需建页.
            if !crate::privileged::userptr::validate_user_writable_aligned::<T>(dst) {
                return false;
            }
        }
        #[cfg(not(feature = "host-test"))]
        {
            // 真实内核: 未驻留但落在可写匿名 VMA 内的页按需建页, 与 EL0 首次
            // 写缺页同语义; 已驻留页仍走可写/COW 判据.
            if !crate::privileged::mm::page_fault::prepare_user_write_range(dst, size) {
                return false;
            }
        }
        // SAFETY: `src` 是有效 `T` 引用, 按 `size_of::<T>()` 字节视作只读切片,
        // 生命周期限于本调用; `T: Copy` 按值复制, 不产生跨线程别名.
        let bytes =
            unsafe { core::slice::from_raw_parts(core::ptr::from_ref(src).cast::<u8>(), size) };
        write_user_bytes(dst, bytes)
    }

    /// Safe 包装: 在 functions 层用, 写一个 repr(C) 结构体到 user 指针.
    ///
    /// 调用方无需 unsafe 块. 判据由 `write_struct` 自带.
    pub fn write_struct_to_user<T: Copy>(dst_ptr: u64, src: &T) -> bool {
        write_struct(dst_ptr, src)
    }

    /// Safe 包装: 写两个 u64 到 user 指针 (`rlim_cur`, `rlim_max`).
    ///
    /// 调用方无需 unsafe 块. 判据由 `write_u64_pair` 自带.
    #[must_use]
    pub fn write_rlimit_to_user(ptr: u64, cur: u64, max: u64) -> bool {
        write_u64_pair(ptr, cur, max)
    }

    /// Safe 包装: 在 functions 层用, 写一个 u64 到 user 指针.
    ///
    /// 调用方无需 unsafe 块. 判据由 `write_u64` 自带.
    #[must_use]
    pub fn write_u64_to_user(dst_ptr: u64, val: u64) -> bool {
        write_u64(dst_ptr, val)
    }

    /// Safe 包装: 从 user 指针读一个 repr(C) 结构体.
    ///
    /// 先做区间判据, 再经页表遍历拷入 `dst` (host 构建为宿主 memcpy);
    /// 不要求对齐, 结果按值写入内核侧 `dst`.
    pub fn read_struct_from_user<T: Copy>(src_ptr: u64, dst: &mut T) -> bool {
        let size = core::mem::size_of::<T>();
        if src_ptr == 0 || !check_user_buf(src_ptr, size as u64) {
            return false;
        }
        // SAFETY: `dst` 是有效 `T` 引用, 按 `size_of::<T>()` 字节视作可写切片,
        // 独占借用 (`&mut T`); 用户源经页表遍历后拷入, 不构造用户侧引用.
        let bytes =
            unsafe { core::slice::from_raw_parts_mut(core::ptr::from_mut(dst).cast::<u8>(), size) };
        read_user_bytes(src_ptr, bytes)
    }

    // ============= 设备输入抽象 =============

    /// `从键盘读取一个字节（x86_64` 专属）。None 表示无数据。
    /// # Safety
    /// FFI 调用，需在中断上下文。
    #[cfg(all(target_arch = "x86_64", not(feature = "kernel_test")))]
    #[must_use]
    pub fn read_keyboard_byte() -> Option<u8> {
        // SAFETY: `keyboard_has_data` / `keyboard_get_char` 是 driver 的 C-ABI 导出;
        // 本函数由中断上下文调用 (`disable_interrupts` 已持有), 两者只轮询键盘控制器.
        unsafe {
            if keyboard_has_data() {
                let c = keyboard_get_char();
                if c > 0 {
                    Some(crate::privileged::glue::u8_from_i32(c))
                } else {
                    None
                }
            } else {
                None
            }
        }
    }

    // ============= 物理内存分配 =============

    /// 分配 count 个连续物理页。
    /// 委托到 `mm::api::pmm_alloc_pages`.
    #[must_use]
    pub fn alloc_pages(count: u64) -> *mut u8 {
        crate::privileged::mm::pmm_alloc_pages(crate::privileged::glue::usize_from_u64(count))
    }

    /// 释放 count 个连续物理页。
    /// 委托到 `mm::api::pmm_free_pages`.
    pub fn free_pages(addr: *mut u8, count: u64) {
        crate::privileged::mm::pmm_free_pages(addr, crate::privileged::glue::usize_from_u64(count));
    }

    // ============= 时间 =============

    /// 从用户指针读一个 u64. None 表示失败.
    ///
    /// 内部执行完整区间判据 (含已映射), 再经页表遍历读取 (不要求对齐).
    #[must_use]
    pub fn read_u64_from_user(src_ptr: u64) -> Option<u64> {
        if src_ptr == 0 || !check_user_buf(src_ptr, 8) {
            return None;
        }
        let mut buf = [0u8; 8];
        if read_user_bytes(src_ptr, &mut buf) {
            Some(u64::from_ne_bytes(buf))
        } else {
            None
        }
    }

    /// 读取 tick 计数（1ms 粒度）。
    /// # Safety
    /// FFI 调用，硬件定时器寄存器读取。
    #[must_use]
    pub fn get_ticks() -> u64 {
        // SAFETY: timer_get_ticks 是 C-ABI 函数，读取 PIT/HPET 计数器，
        // 无副作用。
        unsafe { timer_get_ticks() }
    }

    // ============= smoltcp 网络栈 FFI 包装 =============

    // ============= 链接器符号访问 =============

    /// 内核映像起始虚拟地址。
    /// # Safety
    /// 链接器符号，仅在 boot 后有效。
    #[cfg(all(not(feature = "kernel_test"), target_arch = "x86_64"))]
    // 符号桩化 (host-test): 触发 borrow_as_ptr 的 `&_kernel_start as *const u8`
    // 仅存在于真机分支, expect 须同步收窄.
    #[must_use]
    pub fn kernel_start_ptr() -> *const u8 {
        // 符号桩化 (host-test): host 无 _kernel_start 链接脚本符号且不执行
        // sys_boot_install 内核映像布局查询, 常量中性返回 null.
        #[cfg(not(feature = "host-test"))]
        {
            // SAFETY: _kernel_start 是链接器符号 (extern "C")，是静态地址，
            // boot 后由 VMM 建立映射可读。
            &raw const _kernel_start
        }
        #[cfg(feature = "host-test")]
        {
            core::ptr::null()
        }
    }

    /// 内核映像结束物理地址（已减 `HHDM_OFFSET`）。
    /// # SAFETY: `链接器符号，hhdm_offset` 必须与启动时一致。
    #[cfg(all(not(feature = "kernel_test"), target_arch = "x86_64"))]
    // 符号桩化 (host-test): 触发 borrow_as_ptr 的 `&_kernel_end as *const u8`
    // 仅存在于真机分支, expect 须同步收窄.
    #[must_use]
    pub fn kernel_end_phys(hhdm_offset: usize) -> usize {
        // 符号桩化 (host-test): host 无 _kernel_end 链接脚本符号, 常量中性返回 0.
        #[cfg(not(feature = "host-test"))]
        {
            // SAFETY: `_kernel_end` 是链接脚本导出的符号, 取其地址不解引用;
            // `hhdm_offset` 由 `kernel_end_phys` 的入口契约要求与启动时一致.
            (&raw const _kernel_end as usize).wrapping_sub(hhdm_offset)
        }
        #[cfg(feature = "host-test")]
        {
            // E-04: host 桩分支消费参数, 保持与裸机分支结构对称
            let _ = hhdm_offset;
            0
        }
    }

    // ============= CPU 控制指令集中点 =============

    /// 64 位模式下 `lidt` 读取的伪描述符 (IDTR 内存形态).
    ///
    /// 布局 = 2 字节 limit + 8 字节 base, 共 10 字节. `packed` 是必需的: 默认
    /// `repr(C)` 会把 base 对齐到偏移 8 (总长 16), 而 CPU 按偏移 2 读取 base.
    #[cfg(target_arch = "x86_64")]
    #[repr(C, packed)]
    struct Idtr {
        /// IDT 字节数减一; 0 表示只有第 0 号表项可用 (本处刻意置 0 以制造三重故障).
        limit: u16,
        /// IDT 线性基址; 本处置 0 (limit=0 时不会被解引用).
        base: u64,
    }

    /// 加载空 IDT 后触发异常，重启 `CPU（x86_64`）。
    ///
    /// # Safety
    ///
    /// 本函数不返回；调用方须确保已关闭其他 CPU。
    #[cfg(target_arch = "x86_64")]
    pub unsafe fn reboot_via_idt() -> ! {
        // 形态约束 (㊿ 已修): ① 64 位 IDTR 恒为 10 字节 (2 字节 limit + 8 字节 base),
        // `Idtr` 的 `repr(C, packed)` 布局保证 base 落在偏移 2 且无填充; ② `int 0`
        // 会向当前内核栈压入 EFLAGS/CS/RIP, 故 asm 不声明 `nostack` —— 调用方按
        // `# Safety` 契约在有效内核栈上调用.
        let idtr = Idtr { limit: 0, base: 0 };
        // SAFETY: 本块是 `reboot_via_idt` 的实现体, 其 `# Safety` 契约要求调用方已关闭
        // 其它 CPU (本函数不返回)。`lidt [rdi]` 以 rdi 指向的 10 字节伪描述符加载空 IDT
        // (limit=0, base=0), 随后 `int 0` 在无门可用的 IDT 上触发异常 → 双重故障 →
        // 三重故障复位, 这是 x86 无键盘控制器时的重启手段; 尾部 `spin_loop` 循环只是
        // 复位未生效时的兜底, 不依赖 asm 正常返回。
        unsafe {
            core::arch::asm!(
                "lidt [rdi]",
                "int 0",
                in("rdi") &raw const idtr,
            );
            loop {
                core::hint::spin_loop();
            }
        }
    }

    /// 通过 PSCI `SYSTEM_RESET` 重启（aarch64）。
    ///
    /// # Safety
    ///
    /// 本函数不返回；调用方须确保已关闭其他 CPU。
    #[cfg(target_arch = "aarch64")]
    pub unsafe fn reboot_via_psci() -> ! {
        // 51 (已修): 重启语义现由仓内唯一 PSCI 实现承担 ——
        // `arch/aarch64/psci.rs` 按设备树 `/psci.method` 选择 HVC/SMC conduit
        // (QEMU virt = HVC)、以 `PSCI_SYSTEM_RESET (0x8400_0009)` 作功能号, 并在
        // `invoke` 内声明 SMCCC 破坏的 x1..x3. 本地重写汇编会同时丢掉这三项,
        // 故此处只做转发; `system_reset` 内部在 PSCI 不可用时以写零地址触发异常,
        // 同样不返回, 满足本函数的发散签名.
        crate::privileged::arch::aarch64::psci::system_reset()
    }

    /// ㊿ 回归锁: IDTR 内存形态必须是 CPU 读取的 10 字节 (base 紧跟 limit).
    ///
    /// 旧实参 `&[0u16; 4]` 是 8 字节, `lidt` 会越界多读 2 字节; 若有人把
    /// `Idtr` 改回默认 `repr(C)`, base 会落到偏移 8 且总长变 16, 本测试即红.
    #[cfg(all(test, target_arch = "x86_64"))]
    mod tests {
        use super::Idtr;

        #[test]
        fn idtr_layout_is_cpu_ten_byte_form() {
            assert_eq!(
                core::mem::size_of::<Idtr>(),
                10,
                "64 位 IDTR 必须是 10 字节"
            );
            assert_eq!(
                core::mem::offset_of!(Idtr, base),
                2,
                "base 必须紧跟 2 字节 limit (不能有对齐填充)"
            );
        }
    }
}
