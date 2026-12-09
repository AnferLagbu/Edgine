//! `Edgine` 内核日志系统 (`KLog`)
//!
//! 自举设计 — 零外部依赖:
//!   1. 内建 COM1 串口驱动 (直接 port I/O, 无需 driver 子系统)
//!   2. 64KB 环形缓冲区 (Atomic + Mutex 保护)
//!   3. 级别/分类双重过滤
//!   4. tick 派生 uptime 时间戳 (读 `privileged::timer` 顶层公共 API; 定时器
//!      尚未初始化的早期启动阶段为 `0.000000`)
//!
//! 所有内核模块通过 klog_* FFI 统一输出。

#![deny(missing_docs)]

use core::sync::atomic::{AtomicU8, Ordering};

// 时间戳时基: 只取 timer 顶层 re-export 的公共 API (`get_ticks` / `ticks_to_us`),
// 不进入 `timer::tick` 内部. 方向单向 (klog → timer); timer 侧仅通过 `klog_*!`
// 宏输出日志, 宏不在 `audit_coupling.py` 的 `use` 依赖图上成边.
#[cfg(not(feature = "host-test"))]
use crate::privileged::timer::{get_ticks, ticks_to_us};

// ============================================================================
// 格式化宏 — 统一输出格式: [时间戳][级别][分类] 消息
//
// 输出格式: <ts_s>.<ts_us> [LEVEL] [CATEGORY] message\n
//
// 使用方式:
//   klog!(Info, Boot, "Edgine 启动中...");
//   klog_warn!(Kernel, "告警信息");
//   klog_err!(Driver, "驱动错误: {}", code);
// ============================================================================

/// 单条日志正文的最大字节数 (栈上格式化缓冲区容量)。
pub const KLOG_BUF: usize = 256;

/// 固定容量 (256 字节) 的栈上缓冲区写入器, 收集格式化后的日志字节.
pub struct KlogWriter {
    buf: [u8; KLOG_BUF],
    pos: usize,
}
impl Default for KlogWriter {
    fn default() -> Self {
        Self::new()
    }
}

impl KlogWriter {
    /// 构造空的栈上写入器。
    #[must_use]
    pub const fn new() -> Self {
        Self {
            buf: [0; KLOG_BUF],
            pos: 0,
        }
    }
}

impl core::fmt::Write for KlogWriter {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let bytes = s.as_bytes();
        let len = bytes.len().min(self.buf.len() - self.pos);
        self.buf[self.pos..self.pos + len].copy_from_slice(&bytes[..len]);
        self.pos += len;
        Ok(())
    }
}

impl KlogWriter {
    /// 返回已写入的字节切片。
    #[must_use]
    pub fn as_slice(&self) -> &[u8] {
        &self.buf[..self.pos]
    }
}

/// 借用外部缓冲与游标的写入器, 将格式化结果原地写入并推进游标.
pub struct CursorWriter<'a> {
    buf: &'a mut [u8],
    cursor: &'a mut usize,
}

impl<'a> CursorWriter<'a> {
    /// 借用外部缓冲与游标构造写入器。
    pub fn new(buf: &'a mut [u8], cursor: &'a mut usize) -> Self {
        Self { buf, cursor }
    }
}

impl core::fmt::Write for CursorWriter<'_> {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let bytes = s.as_bytes();
        let remaining = self.buf.len() - *self.cursor;
        let to_write = bytes.len().min(remaining);
        self.buf[*self.cursor..*self.cursor + to_write].copy_from_slice(&bytes[..to_write]);
        *self.cursor += to_write;
        Ok(())
    }
}

/// 按 C ABI sink 符号写出日志的兼容宏 — 转发至安全入口 [`log`]。
///
/// 历史实现于宏内展开 `unsafe extern "C"` 声明 + `unsafe { ... }` 调用, 当宏在
/// `unsafe fn` 体内 (如 GIC / GDT 初始化) 展开时, 该 unsafe 块会被判为「嵌套冗余」
/// (`unused_unsafe`), 而整体删除又会破坏非嵌套展开点 —— 故改由安全入口统一落地。
/// `klog_ffi_info` / `klog_ffi_warn` 自身仍作为 C ABI 入口保留 (供 FFI 调用方直接使用)。
#[macro_export]
macro_rules! klog_ffi {
    (klog_ffi_info, $($arg:tt)*) => {
        $crate::privileged::klog::log(
            $crate::privileged::klog::LogLevel::Info,
            $crate::privileged::klog::LogCategory::Kernel,
            format_args!($($arg)*),
        )
    };
    (klog_ffi_warn, $($arg:tt)*) => {
        $crate::privileged::klog::log(
            $crate::privileged::klog::LogLevel::Warn,
            $crate::privileged::klog::LogCategory::Kernel,
            format_args!($($arg)*),
        )
    };
    (klog_ffi_error, $($arg:tt)*) => {
        $crate::privileged::klog::log(
            $crate::privileged::klog::LogLevel::Error,
            $crate::privileged::klog::LogCategory::Kernel,
            format_args!($($arg)*),
        )
    };
}

/// 通用格式化日志宏 — 单入口，所有模块共用
#[macro_export]
macro_rules! klog_fmt {
    ($lvl:ident, $cat:ident, $($arg:tt)*) => {
        $crate::privileged::klog::log_filtered(
            $crate::privileged::klog::LogLevel::$lvl,
            $crate::privileged::klog::LogCategory::$cat,
            format_args!($($arg)*),
        )
    };
}

/// 便捷宏: 按级别
#[macro_export]
macro_rules! klog_info  { ($cat:ident, $($arg:tt)*) => { $crate::klog_fmt!(Info,  $cat, $($arg)*) }; }
/// 以 Warn 级别输出指定分类的日志。
#[macro_export]
macro_rules! klog_warn  { ($cat:ident, $($arg:tt)*) => { $crate::klog_fmt!(Warn,  $cat, $($arg)*) }; }
/// 以 Error 级别输出指定分类的日志。
#[macro_export]
macro_rules! klog_err   { ($cat:ident, $($arg:tt)*) => { $crate::klog_fmt!(Error, $cat, $($arg)*) }; }
/// 以 Debug 级别输出指定分类的日志。
#[macro_export]
macro_rules! klog_debug { ($cat:ident, $($arg:tt)*) => { $crate::klog_fmt!(Debug, $cat, $($arg)*) }; }
/// 以 Crit 级别输出指定分类的日志。
#[macro_export]
macro_rules! klog_crit  { ($cat:ident, $($arg:tt)*) => { $crate::klog_fmt!(Crit,  $cat, $($arg)*) }; }

/// 便捷宏: 按类别+级别 (常用组合)
#[macro_export]
macro_rules! klog_boot_info  { ($($arg:tt)*) => { $crate::klog_info!(Boot, $($arg)*) }; }
/// 以 Kernel 分类 + Warn 级别输出日志。
#[macro_export]
macro_rules! klog_kern_warn { ($($arg:tt)*) => { $crate::klog_warn!(Kernel, $($arg)*) }; }
/// 以 Kernel 分类 + Error 级别输出日志。
#[macro_export]
macro_rules! klog_kern_err  { ($($arg:tt)*) => { $crate::klog_err!(Kernel, $($arg)*) }; }
/// 以 Driver 分类 + Warn 级别输出日志。
#[macro_export]
macro_rules! klog_drv_warn  { ($($arg:tt)*) => { $crate::klog_warn!(Driver, $($arg)*) }; }
/// 以 Driver 分类 + Error 级别输出日志。
#[macro_export]
macro_rules! klog_drv_err   { ($($arg:tt)*) => { $crate::klog_err!(Driver, $($arg)*) }; }

/// 以 Kernel 分类 + Error 级别输出日志 (历史命名别名)。
#[macro_export]
macro_rules! klog_error { ($($arg:tt)*) => { $crate::klog_err!(Kernel, $($arg)*) }; }
/// 以 Memory 分类 + Info 级别输出日志 (内存分配路径常用)。
#[macro_export]
macro_rules! klog_slab  { ($($arg:tt)*) => { $crate::klog_info!(Memory, $($arg)*) }; }
/// 以 Kernel 分类 + Info 级别输出日志 (简化形式)。
#[macro_export]
macro_rules! klog_info_simple { ($($arg:tt)*) => { $crate::klog_info!(Kernel, $($arg)*) }; }

// ============================================================================
// 端口 I/O 原语 (无需 driver 框架)
// ============================================================================

#[cfg(all(not(feature = "host-test"), target_arch = "x86_64"))]
mod serial_impl {
    const COM1: u16 = 0x3F8;

    #[inline]
    /// # Safety
    /// 端口号须为 x86 16550 兼容 UART 的 8 位寄存器; 本模块只以 `COM1` 及固定偏移调用.
    unsafe fn port_outb(port: u16, value: u8) {
        crate::arch!(outb(port, value));
    }

    #[inline]
    /// # Safety
    /// 端口号须为 x86 16550 兼容 UART 的 8 位寄存器; 本模块只以 `COM1` 及固定偏移调用.
    unsafe fn port_inb(port: u16) -> u8 {
        crate::arch!(inb(port))
    }

    pub fn serial_init() {
        // SAFETY: COM1 = 0x3F8 是 x86 PC 标准 16550 UART 的端口基址; 下述写入
        // 全部是该 UART 配置寄存器 (DLL / DLM / LCR / FCR / MCR) 的整字节写,
        // 寄存器偏移固定为 0..4, 与 `port_outb` 的 8 位宽度一致.
        unsafe {
            port_outb(COM1 + 1, 0x00);
            port_outb(COM1 + 3, 0x80);
            port_outb(COM1, 0x03);
            port_outb(COM1 + 1, 0x00);
            port_outb(COM1 + 3, 0x03);
            port_outb(COM1 + 2, 0xC7);
            port_outb(COM1 + 4, 0x0B);
        }
    }

    pub fn serial_putc(c: u8) {
        // SAFETY: COM1+5 是 16550 的 LSR 寄存器, 循环轮询 THRE 位 (0x20) 等发送
        // 保持寄存器空; COM1 是 THR, 写入 8 位字符. 两个端口都落在 COM1 的 16550 帧内.
        unsafe {
            while (port_inb(COM1 + 5) & 0x20) == 0 {
                core::hint::spin_loop();
            }
            port_outb(COM1, c);
        }
    }
}

#[cfg(all(not(feature = "host-test"), target_arch = "aarch64"))]
mod serial_impl {
    use crate::privileged::arch::uart;

    pub fn serial_init() {
        // UART 已在 entry.rs 中初始化
    }

    pub fn serial_putc(c: u8) {
        // SAFETY: `uart::putc` 的 `# Safety` 要求 UART 已初始化且 PL011 基址已映射;
        // `boot/aarch64/entry.rs` 在 `mmu::init` 之后、日志启用之前调用过 `uart::init`.
        unsafe {
            uart::putc(c);
        }
    }
}

/// host-test 串口桩: 宿主进程里执行端口 I/O (`inb`/`outb`) 必 SIGSEGV,
/// 串口输出在 host 一律丢弃 (host 测试对串口只有文本契约, 无运行期读取).
#[cfg(feature = "host-test")]
mod serial_impl {
    pub fn serial_init() {}

    pub fn serial_putc(_c: u8) {}
}

fn serial_putc_chained(c: u8) {
    serial_impl::serial_putc(c);
}

fn serial_newline() {
    serial_impl::serial_putc(b'\r');
    serial_impl::serial_putc(b'\n');
}

/// 向串口逐字节写出数据, 将换行符转换为 `\r\n`.
///
/// **这是不带跨核独占的写出原语**: 只允许在 `LOG_EMIT_LOCK` 临界区内 (sink 广播) 或
/// 有意不取锁的路径 (panic / early boot) 调用. 一般的控制台写者请用
/// [`console_write_bytes`].
pub fn serial_write_bytes(data: &[u8]) {
    for &byte in data {
        if byte == b'\n' {
            serial_newline();
        } else {
            serial_putc_chained(byte);
        }
    }
}

/// 控制台写出单点的段长上限: 一次持锁写出的字节数上界.
///
/// 串口是逐字节忙等 (`serial_putc` 轮询 TX 空闲), 持锁时长与本段写出字节数成正比;
/// 换行按 `\r\n` 展开 ⇒ 256 输入字节最坏写出 512 字节 (@115200 ≈ 44ms, 每段一个换行
/// 时 ≈ 22ms)。封顶让「本核 IRQ 被屏蔽 + 其余核自旋等同锁」的最坏时长有界.
pub const CONSOLE_EMIT_MAX: usize = 256;

/// 控制台字节流的**行原子**写出单点.
///
/// 为什么需要它: `serial_write_bytes` 直写设备且不经 `LOG_EMIT_LOCK`, 而 klog 的整行
/// 发射在锁内 —— 两条路径并发时, 内核日志的字节流会从用户写出的中间穿过. 实测把
/// `[TLS] PASS: …` 切成 `[TLS] PASS:0.17… [KE …RN] [SMP] …`, 使 QEMU 门禁的整行字面
/// 匹配假阴性. 本函数把所有控制台写者收到与 klog 同一把锁上.
///
/// 语义: 按 `\n` 边界切段 (段含其换行符), 每段一次持锁整体写出; 无换行且超
/// `CONSOLE_EMIT_MAX` 的段在封顶处再切. 于是一条不超上限的行不可能被插入.
///
/// 有意留在锁外的调用方 (改之即自锁死, `LOG_EMIT_LOCK` 不可重入):
/// - [`serial_write_bytes`] 自身 —— 它是 `SerialSink` 与 klog 临界区内的写出原语;
/// - `src/kernel/lib.rs` 的 panic 路径与 early boot (SMP AP 上线 / NUMA / cgroup /
///   session init) —— panic 可能正发生在持锁期间, 取锁会自旋不返.
// SIMPLIFIED: 行原子只在段长上限内成立; 跨调用边界或超上限的长行仍可能在切段处被插入,
// 且用户控制台写出不进 `RING` 与 sink 广播 (与历史口径一致); 需要整块任意长度原子或
// 让 `/proc/klog` 也读到用户写出时再扩展.
pub fn console_write_bytes(data: &[u8]) {
    #[cfg(feature = "host-test")]
    {
        // host 下无并发串口, 且 LOG_EMIT_LOCK 不存在 (与 klog_output 的 no-op 同口径).
        serial_write_bytes(data);
    }
    #[cfg(not(feature = "host-test"))]
    {
        let mut rest = data;
        while !rest.is_empty() {
            let cut = console_emit_segment_len(rest);
            let (segment, tail) = rest.split_at(cut);
            {
                let _emit = LOG_EMIT_LOCK.lock();
                serial_write_bytes(segment);
            }
            // `/dev/console` 是系统控制台: 串口之外还要镜像到**当前 active** VT
            // (Linux console 链语义). 必须在 LOG_EMIT_LOCK 之外 —— 控制台锁先于
            // 帧缓冲锁、且与日志锁不嵌套 (见 `klog_output_baremetal` 第 3 步).
            crate::privileged::console::mirror_line(segment);
            rest = tail;
        }
    }
}

/// 求下一段长度: 首个换行符之后 (含换行), 与 [`CONSOLE_EMIT_MAX`] 取小.
#[cfg(not(feature = "host-test"))]
fn console_emit_segment_len(data: &[u8]) -> usize {
    let line_end = data
        .iter()
        .position(|&b| b == b'\n')
        .map_or(data.len(), |idx| idx + 1);
    line_end.min(CONSOLE_EMIT_MAX)
}

// ============================================================================
// TD-09: LogSink 抽象 — 支持多个输出后端 (串口/网络/块设备)
// ============================================================================

/// 日志输出后端 trait.
///
/// 所有 sink 必须实现: 名称 (调试用) + 字节写入 + 字符串写入.
/// 字符串写入的默认实现是循环调用 `putc`, 多数后端可以重写以提高效率.
///
/// **实现约束**: sink 在 `LOG_EMIT_LOCK` 临界区内被调用 (见该锁文档), 因此其实现
/// 不得再进入 klog 日志路径 — 自旋锁不可重入, 回环即本核死锁.
pub trait LogSink: Sync {
    /// 后端名, 用于 `/proc/sys/klog/sinks` 等接口.
    fn name(&self) -> &'static str;
    /// 写入单字节.
    fn putc(&self, c: u8);
    /// 写入字符串 (默认逐字节).
    fn write_str(&self, s: &str) {
        for &b in s.as_bytes() {
            self.putc(b);
        }
    }
    /// 写入字节流 (默认转 str 走 `write_str`; sink 可重写以避免 UTF-8 校验).
    fn write_bytes(&self, b: &[u8]) {
        if let Ok(s) = core::str::from_utf8(b) {
            self.write_str(s);
        }
    }
}

/// 串口 sink — COM1 / aarch64 UART, 框架自带默认 sink.
pub struct SerialSink;

impl LogSink for SerialSink {
    fn name(&self) -> &'static str {
        "serial"
    }
    fn putc(&self, c: u8) {
        serial_putc_chained(c);
    }
    fn write_str(&self, s: &str) {
        serial_write_bytes(s.as_bytes());
    }
    fn write_bytes(&self, b: &[u8]) {
        serial_write_bytes(b);
    }
}

/// TD-09: 全局 sink 注册表 (静态数组, 不依赖分配器).
///
/// 容量固定为 4, 超出时返回 None. 本表自身的读改写由 `LOG_SINKS` 自旋锁保护;
/// 而**一条日志的跨核独占**由 `LOG_EMIT_LOCK` 负责 (见其文档).
/// 增删接口在 functions 层通过 `/proc/sys/klog/sinks` 暴露.
pub const MAX_LOG_SINKS: usize = 4;

// `*const dyn LogSink` 是宽指针 (含 vtable), 不能用 `core::ptr::null` 在 const 上下文构造.
// 改用 `usize` 薄指针存储, 0 表示未注册, 重建时 union-cast 回去.
#[repr(C)]
#[derive(Copy, Clone)]
union SinkPtr {
    raw: usize,
    fat: *const dyn LogSink,
}
const fn null_sink_ptr() -> SinkPtr {
    SinkPtr { raw: 0 }
}
const fn make_null_sinks() -> [SinkPtr; MAX_LOG_SINKS] {
    [
        null_sink_ptr(),
        null_sink_ptr(),
        null_sink_ptr(),
        null_sink_ptr(),
    ]
}
// SAFETY: 注册的 sink 是 `&'static dyn LogSink`, 而 trait 约束 `LogSink: Sync`,
// 其共享引用可跨线程使用; SinkPtr 只是该宽指针的 raw/fat 存储载体, 一切读写都在
// `LOG_SINKS` 的 IrqSpinLock 临界区内, 故整体可跨线程转移.
unsafe impl Send for SinkPtr {}
// SAFETY: 同 Send 的依据: 对 SinkPtr 的唯一访问面是 `LOG_SINKS` 的 IrqSpinLock
// 临界区, 该锁保证任一时刻只有一个核读写 union 的两个视图.
unsafe impl Sync for SinkPtr {}
static LOG_SINKS: crate::privileged::sync::IrqSpinLock<[SinkPtr; MAX_LOG_SINKS]> =
    crate::privileged::sync::IrqSpinLock::new(make_null_sinks());
static LOG_SINK_COUNT: AtomicU8 = AtomicU8::new(0);

/// 整行日志发射的跨核互斥锁 (保护串口写出 + 环形缓冲区).
///
/// 为什么 `interrupt_disable()` 不足以承担这个职责: 它只屏蔽**本核**中断, 而串口
/// 与日志环形缓冲区是**全局**资源; SMP 上线后另一核同样在写, 两条消息的字节流会
/// 互相插入, 整行被拆散 (历史表现: `VFS ready` 被写成两行, 使 QEMU 启动门槛的
/// 里程碑匹配以约 1/4 概率假阴性). 因此整条消息必须在跨核锁内一次写完.
///
/// 持锁期间的约束 (自旋锁不可重入, 违反即本核自旋死锁):
/// - 只允许 sink 写出与 `RING` 推进, 不得回调任何会再进 klog 的代码;
/// - `LogSink` 实现不得调用 klog 宏 (注册时已含 serial, 其写出路径不回环);
/// - 图形控制台 (`gfx_console_write`) 有意留在临界区外, 避免与 console 锁形成嵌套.
// B08-14 同口径: 仅裸机日志路径使用; host-test 下 klog no-op, 不设锁避免死静态.
#[cfg(not(feature = "host-test"))]
static LOG_EMIT_LOCK: crate::privileged::sync::IrqSpinLock<()> =
    crate::privileged::sync::IrqSpinLock::new(());

/// 整行缓冲区容量: 正文上限 `KLOG_BUF` + 时间戳 (≤ 20) + 级别 (6) + ` [CAT] ` (≤ 10).
#[cfg(not(feature = "host-test"))]
const KLOG_LINE_MAX: usize = KLOG_BUF + 48;

/// 注册 sink, 失败返回 `None` (已满).
///
/// # Safety
/// `sink` 必须是 `'static` (其内部任何状态都不可被释放).
pub unsafe fn klog_register_sink(sink: &'static dyn LogSink) -> Option<usize> {
    let idx = LOG_SINK_COUNT.load(Ordering::SeqCst) as usize;
    if idx >= MAX_LOG_SINKS {
        return None;
    }
    let ptr = core::ptr::from_ref::<dyn LogSink>(sink);
    let mut sinks = LOG_SINKS.lock();
    sinks[idx] = SinkPtr { fat: ptr };
    drop(sinks);
    LOG_SINK_COUNT.store(
        crate::privileged::glue::low_u8_from_usize(idx + 1),
        Ordering::SeqCst,
    );
    Some(idx)
}

/// 列出已注册 sink 数量.
pub fn klog_sink_count() -> usize {
    LOG_SINK_COUNT.load(Ordering::SeqCst) as usize
}

/// 取出 idx 处的 sink 引用 (idx < count 时必非空).
///
/// # Safety
/// 调用方必须保证 `idx < klog_sink_count()` 且 sink 仍 `'static` 有效.
pub unsafe fn klog_sink_at(idx: usize) -> Option<&'static dyn LogSink> {
    let sinks = LOG_SINKS.lock();
    let entry = sinks[idx];
    drop(sinks);
    // SAFETY: SinkPtr 是 union, raw/fat 共享存储, 注册时写入 fat 有效.
    let fat = unsafe { entry.fat };
    if fat.is_null() {
        None
    } else {
        // SAFETY: 注册时保证非空且 'static.
        Some(unsafe { &*fat })
    }
}

/// 取出 idx 处的 sink 名称. 越界返回 `None`.
///
/// 名称所有权属于 sink 实现 (`'static str`). 名称存放在 sink 自身的 vtable
/// 数据中, 只要 sink 仍注册, 名称引用就一直有效.
///
/// 这是一个**安全** API: 不需要 unsafe 块, 调用方在 functions 层可放心使用.
pub fn klog_sink_name_at(idx: usize) -> Option<&'static str> {
    let n = LOG_SINK_COUNT.load(Ordering::SeqCst) as usize;
    if idx >= n {
        return None;
    }
    // SAFETY: idx < n, 满足 klog_sink_at 的契约; 仅取 name() 后立即丢弃 sink 引用.

    unsafe { klog_sink_at(idx) }.map(LogSink::name)
}

/// 广播字符串到所有已注册 sink. 空注册表时直接返回.
pub fn klog_broadcast(s: &str) {
    let n = klog_sink_count();
    for i in 0..n {
        // SAFETY: i < n 即 idx < count, 满足 klog_sink_at 的契约.
        if let Some(sink) = unsafe { klog_sink_at(i) } {
            sink.write_str(s);
        }
    }
}

/// 广播字节流到所有已注册 sink.
pub fn klog_broadcast_bytes(b: &[u8]) {
    let n = klog_sink_count();
    for i in 0..n {
        // SAFETY: i < n 即 idx < count, 满足 klog_sink_at 的契约.
        if let Some(sink) = unsafe { klog_sink_at(i) } {
            sink.write_bytes(b);
        }
    }
}

/// 启动时注册默认 sink (serial).
///
/// 由 `klog_init` 在 `serial_impl::serial_init()` 之后、置 `KLOG_INIT` 之前调用
/// (顺序不可互换: 首条 `klog_output` 写出前必须已有 sink).
pub fn klog_register_defaults() {
    static SERIAL: SerialSink = SerialSink;
    // 忽略理由：默认 sink 仅注册一次；失败时日志系统尚无 sink，无法再以日志报告。
    // SAFETY: SERIAL 是 'static.
    let _ = unsafe { klog_register_sink(&SERIAL) };
}

// ============================================================================
// 环形缓冲区
// ============================================================================
//
// B08-14: 环形缓冲区仅裸机日志路径 (klog_output_baremetal) 使用, host-test 下
// klog no-op, 整体 cfg 掉消除 dead_code 警告.

#[cfg(not(feature = "host-test"))]
// K-08 余量切片: 默认环从 128 KiB 降到 64 KiB, 保留 256B 尾部余量, 使 `.bss`
// 收尾不越过 `USER_CODE_BASE`; 诊断需要更长历史时再单独评估大环载体.
const RING_SIZE: usize = 64 * 1024 - 256;

#[cfg(not(feature = "host-test"))]
struct RingBuf {
    data: [u8; RING_SIZE],
    head: usize,
    tail: usize,
    total: u64,
}

#[cfg(not(feature = "host-test"))]
impl RingBuf {
    fn push(&mut self, b: u8) {
        self.data[self.tail] = b;
        self.tail = (self.tail + 1) % RING_SIZE;
        if self.tail == self.head {
            self.head = (self.head + 1) % RING_SIZE;
        }
        self.total = self.total.wrapping_add(1);
    }

    fn push_str(&mut self, s: &[u8]) {
        for &b in s {
            self.push(b);
        }
    }

    /// 当前有效历史字节数 (`head` → `tail`; 已被覆盖的前段不计入).
    fn history_len(&self) -> usize {
        (self.tail + RING_SIZE - self.head) % RING_SIZE
    }

    /// 从逻辑偏移 (`0` = 最旧一个字节) 起拷贝最多 `out.len()` 字节, 返回拷贝数.
    ///
    /// 偏移落在有效历史之外时返回 0; 尾部不足部分不补零, 由调用方按返回长度截断.
    fn copy_from(&self, offset: usize, out: &mut [u8]) -> usize {
        let len = self.history_len();
        let mut n = 0usize;
        while n < out.len() && offset + n < len {
            out[n] = self.data[(self.head + offset + n) % RING_SIZE];
            n += 1;
        }
        n
    }
}

#[cfg(not(feature = "host-test"))]
struct RingLock {
    inner: core::cell::UnsafeCell<RingBuf>,
}
// SAFETY: `RING` 是 `.bss` 静态缓冲, 唯一访问点是 `klog_output` 在 `LOG_EMIT_LOCK`
// 临界区内经 `&mut *RING.inner.get()` 取得独占引用 (该锁不可重入, 跨核与中断都已独占),
// 故不存在并发的 `&` / `&mut` 别名; UnsafeCell 在此只承担 static 的内部可变性.
#[cfg(not(feature = "host-test"))]
unsafe impl Sync for RingLock {}

/// 全局环形缓冲 (64KiB 缓冲区常驻 `.bss`).
///
/// 缓冲区数组直接写在 `static` 初值里 —— 静态初值不经函数体, 不会被
/// `large_stack_arrays` 误判为栈上分配 (函数体内构造会额外产生 64KiB 的
/// 栈临时量再搬入 `.bss`).
#[cfg(not(feature = "host-test"))]
static RING: RingLock = RingLock {
    inner: core::cell::UnsafeCell::new(RingBuf {
        data: [0; RING_SIZE],
        head: 0,
        tail: 0,
        total: 0,
    }),
};

/// 按行切分一块环快照, 把每条完整行 (含行尾 `\n`) 依次交给 `emit`,
/// 返回消耗的字节数 (即最后一条完整行的末尾偏移).
///
/// 块内没有换行时返回 0 且不回调 —— 只可能是最旧一行被覆盖截断, 该块整体放弃.
/// 单测覆盖本函数 (`cargo test --features host-test` 下环不存在, 但切分口径可测).
#[cfg(any(test, not(feature = "host-test")))]
fn emit_complete_lines(bytes: &[u8], emit: &mut impl FnMut(&[u8])) -> usize {
    let mut offset = 0usize;
    while let Some(pos) = bytes[offset..].iter().position(|&b| b == b'\n') {
        let end = offset + pos + 1;
        emit(&bytes[offset..end]);
        offset = end;
    }
    offset
}

/// 把环形缓冲里现存的历史日志回放到当前可见控制台.
///
/// 帧缓冲控制台 (`GfxConsole`) 在 `gfx_console_init` 之前不存在, 屏上只能从接管
/// 那一刻开始出字; 回放把接管前积在环里的行按写入顺序补画一遍, 使屏上历史从第一条
/// 起连续 —— 与 Linux `fbcon` 接管时按 console `CON_PRINTBUFFER` 回放 log buffer 同构.
///
/// 锁口径与 `klog_output` 一致: 环只在 `LOG_EMIT_LOCK` 临界区内取快照,
/// `mirror_line` 一律在锁外调用, 不引入 `LOG_EMIT_LOCK → 控制台锁` 的嵌套边.
///
/// **调用时机**: BSP 单线程 boot 阶段, 帧缓冲控制台刚接管、尚未输出任何行时.
/// 回放期间若有新写入推进环, 覆盖的只会是最旧段: 最坏表现是首行残缺, 不会重复.
///
/// host-test 下 klog 整体 no-op (`RING` 不存在), 本函数为空实现.
#[cfg(feature = "host-test")]
pub fn replay_to_console() {}

/// 把环形缓冲里现存的历史日志回放到当前可见控制台.
///
/// 语义与 host-test 空实现同源 (见上方同名条目); 实装为裸机路径.
#[cfg(not(feature = "host-test"))]
pub fn replay_to_console() {
    // 总长只取一次快照: 环只增不减, 按这个长度回放即覆盖调用时刻的全部历史.
    let total = {
        let _emit = LOG_EMIT_LOCK.lock();
        // SAFETY: 环的唯一写入点在 `klog_output` 的同一临界区内; 本处只取 `&`
        //         读快照, 不越过 `total`, 不与写入构成别名或越界.
        unsafe { &*RING.inner.get() }.history_len()
    };
    // 单行上限 `KLOG_LINE_MAX`: 一次拷贝必能覆盖整行, 行尾一定落在块内.
    let mut buf = [0u8; KLOG_LINE_MAX];
    let mut offset = 0usize;
    while offset < total {
        let n = {
            let _emit = LOG_EMIT_LOCK.lock();
            // SAFETY: 同 `klog_output` — 本临界区内独占 `RING`; 这里只读.
            unsafe { &*RING.inner.get() }.copy_from(offset, &mut buf)
        };
        if n == 0 {
            break;
        }
        let consumed = emit_complete_lines(&buf[..n], &mut |line| {
            crate::privileged::console::mirror_line(line);
        });
        // 块内没有行尾: 最旧一行被覆盖截断, 丢弃该块继续, 不因一行残缺丢掉整段历史.
        offset += if consumed == 0 { n } else { consumed };
    }
}

// ============================================================================
// 全局状态
// ============================================================================

static MIN_LEVEL: AtomicU8 = AtomicU8::new(LogLevel::Info as u8);
/// klog 是否已完成初始化 (`klog_init` 置位).
pub static KLOG_INIT: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

// ============================================================================
// 日志级别 / 分类
// ============================================================================

/// 日志级别 (Debug < Info < Note < Warn < Error < Crit).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum LogLevel {
    /// 调试级 (最详细)。
    Debug = 0,
    /// 信息级。
    Info = 1,
    /// 提示级 (比 Info 更值得注意)。
    Note = 2,
    /// 告警级。
    Warn = 3,
    /// 错误级。
    Error = 4,
    /// 严重级 (最高)。
    Crit = 5,
}

/// 日志分类 (Boot/Kernel/Memory/... 用于输出前缀与过滤).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum LogCategory {
    /// 启动阶段。
    Boot = 0,
    /// 内核通用。
    Kernel = 1,
    /// 内存管理。
    Memory = 2,
    /// 进程管理。
    Process = 3,
    /// 文件系统。
    FS = 4,
    /// 网络子系统。
    Net = 5,
    /// 驱动子系统。
    Driver = 6,
    /// 系统调用。
    Syscall = 7,
    /// 进程间通信。
    Ipc = 8,
    /// 安全子系统。
    Security = 9,
    /// 测试。
    Test = 10,
    /// 同步原语。
    Sync = 11,
    /// 交换子系统。
    Swap = 12,
    /// ACPI 子系统。
    Acpi = 13,
    /// 定时器子系统。
    Timer = 14,
}

// B08-14: prefix/name 仅裸机日志路径 (klog_output_baremetal) 使用, host-test 下 cfg 掉.
#[cfg(not(feature = "host-test"))]
impl LogLevel {
    fn prefix(&self) -> &[u8] {
        match self {
            Self::Debug => b"[DBG] ",
            Self::Info => b"[INFO]",
            Self::Note => b"[NOTE]",
            Self::Warn => b"[WARN]",
            Self::Error => b"[ERR] ",
            Self::Crit => b"[CRIT]",
        }
    }
}

#[cfg(not(feature = "host-test"))]
impl LogCategory {
    fn name(&self) -> &[u8] {
        match self {
            Self::Boot => b"BOOT",
            Self::Kernel => b"KERN",
            Self::Memory => b"MEM",
            Self::Process => b"PROC",
            Self::FS => b"FS",
            Self::Net => b"NET",
            Self::Driver => b"DRV",
            Self::Syscall => b"SYSCALL",
            Self::Ipc => b"IPC",
            Self::Security => b"SEC",
            Self::Test => b"TEST",
            Self::Sync => b"SYNC",
            Self::Swap => b"SWAP",
            Self::Acpi => b"ACPI",
            Self::Timer => b"TIMER",
        }
    }
}

// ============================================================================
// 辅助
// ============================================================================

/// C 字符串扫描上限 (字节): 与历史行为一致, 上限内无 NUL 即视为截断.
const CSTR_MAX: usize = 1024;

/// 读取 C 字符串到调用方提供的缓冲 (零分配, 生命周期绑定 `out`).
///
/// # Safety
///
/// `ptr` 必须指向以 NUL 结尾且整段可读的缓冲 —— 该契约由九个 `klog_*` 入口与
/// `klog_write` 的 C 侧契约传递而来 (见下方单源段)。`out` 的长度即 `CSTR_MAX`
/// 扫描上限。
unsafe fn cstr_slice(ptr: *const u8, out: &mut [u8; CSTR_MAX]) -> &[u8] {
    if ptr.is_null() {
        return b"(null)";
    }
    // SAFETY: ptr 非空由上方分支保证; 「NUL 结尾且可读」由本 fn 的 `# Safety`
    // 契约传递; out 的容量 `CSTR_MAX` 同时是扫描硬上限, 上限内无 NUL 即返回
    // None (调用方已按历史语义映射为 "(truncated)")。
    match unsafe { crate::privileged::glue::cstr_into(ptr, out) } {
        Some(bytes) => bytes,
        None => b"(truncated)",
    }
}

/// 格式化 uptime 微秒数 → 栈上 buffer (最小化依赖)
///
/// 显示 `秒.微秒`。时基取 **tick 派生 uptime** (`ticks_to_us(get_ticks())`)，与
/// `hrtimer_clock_read()` / `sleep` / `proc` 记账同一源，粒度 = 1 tick (1000Hz 下
/// 1ms，故后三位恒为 `000`).
///
/// 历史实现直接取裸 TSC 并按「假设 ~3GHz」折算 (`tsc / 3000`)，与内核 tick 时基
/// 背离 1.43× (QEMU 实测 TSC 2.096 GHz)：日志前缀的「秒」比真实时间慢 43%，曾直接
/// 导致「有效 tick 频率约 1400/s」的误判 —— 见
/// `docs/plan/net-e2e-tcp-echo-flakiness.md` §6 P-3。
#[cfg(not(feature = "host-test"))]
fn format_ts(buf: &mut [u8; 32], total_us: u64) -> &[u8] {
    let sec = total_us / 1_000_000;
    let us = total_us % 1_000_000;
    let mut pos = 0usize;
    // 写 sec
    let s = sec;
    if s == 0 {
        buf[pos] = b'0';
        pos += 1;
    } else {
        let mut tmp = [0u8; 20];
        let mut n = 0;
        let mut v = s;
        while v > 0 {
            tmp[n] = (v % 10) as u8 + b'0';
            n += 1;
            v /= 10;
        }
        while n > 0 {
            n -= 1;
            buf[pos] = tmp[n];
            pos += 1;
        }
    }
    buf[pos] = b'.';
    pos += 1;
    // 写 us (6 位补零)
    for i in (0..6).rev() {
        let digit = (us / 10u64.pow(i)) % 10;
        buf[pos] = digit as u8 + b'0';
        pos += 1;
    }
    buf[pos] = b' ';
    pos += 1;
    &buf[..pos]
}

// ============================================================================
// 核心输出
// ============================================================================

fn klog_output(level: LogLevel, cat: LogCategory, msg: &[u8]) {
    // B08-14 前置: host-test (std) 下 klog no-op — cli/MMIO sink 为裸机专属
    // (host 用户态执行特权指令 SIGSEGV). 日志功能在 host 测试非被测对象, 丢弃即可.
    #[cfg(feature = "host-test")]
    {
        let _ = (level, cat, msg);
    }
    #[cfg(not(feature = "host-test"))]
    {
        klog_output_baremetal(level, cat, msg);
    }
}

#[cfg(not(feature = "host-test"))]
fn klog_output_baremetal(level: LogLevel, cat: LogCategory, msg: &[u8]) {
    // 1. 锁外组装整行: 时间戳 + 级别 + 分类 + 正文 + 换行.
    //    格式计算 (含 ticks→us 换算) 全部放在临界区之外, 使持锁时间只与串口字节数
    //    成正比; 组装成**单个**缓冲区也让 sink 只看到一次完整写入, 不给交错留缝.
    let total_us = ticks_to_us(get_ticks());
    let mut ts_buf = [0u8; 32];
    let ts = format_ts(&mut ts_buf, total_us);

    let mut line = [0u8; KLOG_LINE_MAX];
    let mut pos = 0usize;
    // 截断式追加: 超出 `KLOG_LINE_MAX` 的部分丢弃 (正文本身已有 `KLOG_BUF` 上限,
    // 正常路径不触发; 触发时宁可短一行, 也不能越界写栈缓冲区).
    let mut append = |src: &[u8]| {
        let n = src.len().min(line.len() - pos);
        line[pos..pos + n].copy_from_slice(&src[..n]);
        pos += n;
    };
    append(ts);
    append(level.prefix());
    append(b" [");
    append(cat.name());
    append(b"] ");
    append(msg);
    append(b"\n");
    let line = &line[..pos];

    // 2. 临界区: 跨核独占串口 + 环形缓冲区, 整行一次写完.
    //    TD-09: 走 sink 抽象 (注册时已默认含 serial); 换行已在整行内 (serial sink
    //    负责 \n → \r\n, 其他 sink 可重写 write_bytes 特殊处理).
    let emit = LOG_EMIT_LOCK.lock();
    klog_broadcast_bytes(line);

    // SAFETY: `RING` 的全部写入点都在本临界区内, `emit` 保证跨核与中断独占
    let ring = unsafe { &mut *RING.inner.get() };
    ring.push_str(line);
    drop(emit);

    // 3. 可见控制台在锁外 (console 有自己的互斥, 不与日志锁嵌套)
    //    必须喂整行 (含时间戳/级别/分类/换行), 与串口 sink 同口径; 只喂 `msg`
    //    会丢掉记录边界, 控制台会把相邻日志首尾粘连, 只能按列宽硬折行.
    //    派发面 = 帧缓冲控制台 / VGA 文本控制台 (互斥, 见 `console::mirror_line`).
    crate::privileged::console::mirror_line(line);
}

// ============================================================================
// 公共 API
// ============================================================================

/// Safe 日志入口 — 供 functions 层调用, 无 unsafe 展开。
///
/// 将 `format_args!` 格式化到栈缓冲区后调用 `klog_output`,
/// 整个调用链对调用方完全 safe。
pub fn log(level: LogLevel, cat: LogCategory, args: core::fmt::Arguments<'_>) {
    let mut w = KlogWriter::new();
    let _ = core::fmt::Write::write_fmt(&mut w, args);
    klog_output(level, cat, w.as_slice());
}

/// 带级别过滤的 Safe 日志入口 — 供 `klog_fmt!` 宏 (即 `klog_info!` 等) 使用。
///
/// 与 [`log`] 的差异是保留 `MIN_LEVEL` 级别过滤 (与 C ABI 入口 `klog_write` 同口径),
/// 使 `klog_debug!` 等低级别宏在默认级别下静默; 过滤发生在格式化之前。
pub fn log_filtered(level: LogLevel, cat: LogCategory, args: core::fmt::Arguments<'_>) {
    if (level as u8) < MIN_LEVEL.load(Ordering::Relaxed) {
        return;
    }
    log(level, cat, args);
}

/// Safe 便捷函数: Info 级别
pub fn log_info(cat: LogCategory, args: core::fmt::Arguments<'_>) {
    log(LogLevel::Info, cat, args);
}

/// Safe 便捷函数: Warn 级别
pub fn log_warn(cat: LogCategory, args: core::fmt::Arguments<'_>) {
    log(LogLevel::Warn, cat, args);
}

/// Safe 便捷函数: Error 级别
pub fn log_err(cat: LogCategory, args: core::fmt::Arguments<'_>) {
    log(LogLevel::Error, cat, args);
}

/// Safe 便捷函数: Debug 级别
pub fn log_debug(cat: LogCategory, args: core::fmt::Arguments<'_>) {
    log(LogLevel::Debug, cat, args);
}

/// Safe 便捷函数: Crit 级别
pub fn log_crit(cat: LogCategory, args: core::fmt::Arguments<'_>) {
    log(LogLevel::Crit, cat, args);
}

/// 设置日志最低输出级别 (低于该级别的日志被丢弃).
pub fn klog_set_level(level: LogLevel) {
    MIN_LEVEL.store(level as u8, Ordering::Relaxed);
}

/// 获取当前日志最低输出级别.
pub fn klog_get_level() -> LogLevel {
    match MIN_LEVEL.load(Ordering::Relaxed) {
        0 => LogLevel::Debug,
        1 => LogLevel::Info,
        2 => LogLevel::Note,
        3 => LogLevel::Warn,
        4 => LogLevel::Error,
        _ => LogLevel::Crit,
    }
}

// ============================================================================
// FFI 桩 → 全部实现在此
// ============================================================================

// SAFETY: FFI 导出函数，通过 C ABI 与外部代码互操作
#[unsafe(no_mangle)]
///
/// # Safety
///
/// 在任何日志记录前必须且只能调用一次.
///
/// 实装次序固定为: `serial_impl::serial_init()` → `klog_register_defaults()` →
/// `KLOG_INIT.store(true)` → 首条 "`KLog` initialized" 日志; 串口硬件须在调用前就绪.
pub unsafe extern "C" fn klog_init() {
    serial_impl::serial_init();
    // 注册默认 serial sink, 否则 klog_broadcast_bytes 无 sink 可写
    klog_register_defaults();
    KLOG_INIT.store(true, Ordering::Release);
    klog_output(LogLevel::Info, LogCategory::Boot, b"KLog initialized");
}

// SAFETY: FFI 导出函数，通过 C ABI 与外部代码互操作
#[unsafe(no_mangle)]
///
/// # Safety
///
/// `msg`/`fmt` 是指向以 NUL 结尾的 C 字符串的有效指针, 所在内存可由内核访问.
pub unsafe extern "C" fn klog_write(
    level: u8,
    cat: u8,
    _file: *const u8,
    _func: *const u8,
    _line: u32,
    fmt: *const u8,
) -> i32 {
    // SAFETY: 本块是 `klog_write` 的实现体。C 侧契约: `fmt` 指向 NUL 终止的可读缓冲
    // (同下方单源段的入口族契约); `_file` / `_func` / `_line` 三个形参在本实现中
    // 未使用, 不解引用。null fmt 提前返回 -1; level 只接受 0..5 (其余返回 -1),
    // cat 经 match 全枚举兜底为 Kernel ⇒ 不构造非法枚举值; MIN_LEVEL 过滤提前返回 0。
    // `fmt.cast::<u8>()` 只改元素类型不改地址, 交 `cstr_slice` 取得带 1024 字节上限
    // 的切片后由 `klog_output` 同步消费, 不留存指针、不写 C 侧内存。
    unsafe {
        if fmt.is_null() {
            return -1;
        }

        let lvl = match level {
            0 => LogLevel::Debug,
            1 => LogLevel::Info,
            2 => LogLevel::Note,
            3 => LogLevel::Warn,
            4 => LogLevel::Error,
            5 => LogLevel::Crit,
            _ => return -1,
        };

        let category = match cat {
            0 => LogCategory::Boot,
            2 => LogCategory::Memory,
            3 => LogCategory::Process,
            4 => LogCategory::FS,
            5 => LogCategory::Net,
            6 => LogCategory::Driver,
            7 => LogCategory::Syscall,
            8 => LogCategory::Ipc,
            9 => LogCategory::Security,
            10 => LogCategory::Test,
            11 => LogCategory::Sync,
            12 => LogCategory::Swap,
            13 => LogCategory::Acpi,
            14 => LogCategory::Timer,
            _ => LogCategory::Kernel,
        };

        let min = MIN_LEVEL.load(Ordering::Relaxed);
        if i32::from(level) < i32::from(min) {
            return 0;
        }

        let mut buf = [0u8; CSTR_MAX];
        let msg = cstr_slice(fmt.cast::<u8>(), &mut buf);
        klog_output(lvl, category, msg);
        0
    }
}

// === unsafe 依据单源 (klog 的 C ABI 日志入口族) ===
// 下面九个 `klog_*` 导出函数形态完全一致, 依据单源化于此, 逐处只写该处特有的
// 级别/分类与指针类型:
//   C 侧契约: 实参指向以 NUL 结尾、整段可由内核读取的字节缓冲 (`*const u8` 或
//   `*const i8` —— 二者按 C ABI 同宽同布局, `cast::<u8>()` 只改元素类型不改地址),
//   且在本调用返回前不被并发修改或释放。
//   本侧义务: 空指针提前返回不解引用; 经 `cstr_slice` 取得带 1024 字节扫描上限的
//   切片后交 `klog_output`。后者在调用内同步消费该切片 (截断式拷贝进 KLOG_LINE_MAX
//   行缓冲 → 串口 sink → 环形缓冲 → 图形控制台), **不留存指针**, 故返回后 C 侧可
//   立即释放或复用该缓冲。
//   共同不变量: 无返回值、不转移所有权、不写 C 侧内存; 级别与分类是编译期常量,
//   不经 C 侧传入, 故无非法级别/分类的校验面。

// SAFETY: FFI 导出函数，通过 C ABI 与外部代码互操作
#[unsafe(no_mangle)]
///
/// # Safety
///
/// `msg`/`fmt` 是指向以 NUL 结尾的 C 字符串的有效指针, 所在内存可由内核访问.
pub unsafe extern "C" fn klog_ffi_info(msg: *const u8) {
    // SAFETY: 类别 D (见上方单源段)。本处是 `klog_ffi_info`: 级别 Info / 分类 Kernel,
    // `*const u8` 直接交 `cstr_slice`, 无 cast。
    // 空指针提前返回, 消息在调用内同步消费不留存, 不写 C 侧内存。
    unsafe {
        if msg.is_null() {
            return;
        }
        let mut buf = [0u8; CSTR_MAX];
        let s = cstr_slice(msg, &mut buf);
        klog_output(LogLevel::Info, LogCategory::Kernel, s);
    }
}

// SAFETY: FFI 导出函数，通过 C ABI 与外部代码互操作
#[unsafe(no_mangle)]
///
/// # Safety
///
/// `msg`/`fmt` 是指向以 NUL 结尾的 C 字符串的有效指针, 所在内存可由内核访问.
pub unsafe extern "C" fn klog_ffi_warn(msg: *const u8) {
    // SAFETY: 类别 D (见上方单源段)。本处是 `klog_ffi_warn`: 级别 Warn / 分类 Kernel,
    // `*const u8` 直接交 `cstr_slice`, 无 cast。
    // 空指针提前返回, 消息在调用内同步消费不留存, 不写 C 侧内存。
    unsafe {
        if msg.is_null() {
            return;
        }
        let mut buf = [0u8; CSTR_MAX];
        let s = cstr_slice(msg, &mut buf);
        klog_output(LogLevel::Warn, LogCategory::Kernel, s);
    }
}

// SAFETY: FFI 导出函数，通过 C ABI 与外部代码互操作
#[unsafe(no_mangle)]
///
/// # Safety
///
/// `msg`/`fmt` 是指向以 NUL 结尾的 C 字符串的有效指针, 所在内存可由内核访问.
pub unsafe extern "C" fn klog_ffi_error(msg: *const u8) {
    // SAFETY: 类别 D (见上方单源段)。本处是 `klog_ffi_error`: 级别 Error / 分类 Kernel,
    // `*const u8` 直接交 `cstr_slice`, 无 cast。
    // 空指针提前返回, 消息在调用内同步消费不留存, 不写 C 侧内存。
    unsafe {
        if msg.is_null() {
            return;
        }
        let mut buf = [0u8; CSTR_MAX];
        let s = cstr_slice(msg, &mut buf);
        klog_output(LogLevel::Error, LogCategory::Kernel, s);
    }
}

// SAFETY: FFI 导出函数，通过 C ABI 与外部代码互操作
#[unsafe(no_mangle)]
///
/// # Safety
///
/// `msg`/`fmt` 是指向以 NUL 结尾的 C 字符串的有效指针, 所在内存可由内核访问.
pub unsafe extern "C" fn klog_net(fmt: *const u8) {
    // SAFETY: 类别 D (见上方单源段)。本处是 `klog_net`: 级别 Info / 分类 Net,
    // `*const u8` 经 `cast::<u8>()` 是恒等转换。
    // 空指针提前返回, 消息在调用内同步消费不留存, 不写 C 侧内存。
    unsafe {
        if fmt.is_null() {
            return;
        }
        let mut buf = [0u8; CSTR_MAX];
        let s = cstr_slice(fmt.cast::<u8>(), &mut buf);
        klog_output(LogLevel::Info, LogCategory::Net, s);
    }
}

// SAFETY: FFI 导出函数，通过 C ABI 与外部代码互操作
#[unsafe(no_mangle)]
///
/// # Safety
///
/// `msg`/`fmt` 是指向以 NUL 结尾的 C 字符串的有效指针, 所在内存可由内核访问.
pub unsafe extern "C" fn klog_net_err(fmt: *const u8) {
    // SAFETY: 类别 D (见上方单源段)。本处是 `klog_net_err`: 级别 Error / 分类 Net,
    // `*const u8` 经 `cast::<u8>()` 是恒等转换。
    // 空指针提前返回, 消息在调用内同步消费不留存, 不写 C 侧内存。
    unsafe {
        if fmt.is_null() {
            return;
        }
        let mut buf = [0u8; CSTR_MAX];
        let s = cstr_slice(fmt.cast::<u8>(), &mut buf);
        klog_output(LogLevel::Error, LogCategory::Net, s);
    }
}

// SAFETY: FFI 导出函数，通过 C ABI 与外部代码互操作
#[unsafe(no_mangle)]
///
/// # Safety
///
/// `msg`/`fmt` 是指向以 NUL 结尾的 C 字符串的有效指针, 所在内存可由内核访问.
pub unsafe extern "C" fn klog_init_msg(fmt: *const i8) {
    // SAFETY: 类别 D (见上方单源段)。本处是 `klog_init_msg`: 级别 Info / 分类 Boot,
    // `*const i8` 经 `cast::<u8>()` 只改元素符号性, 地址与字节值不变。
    // 空指针提前返回, 消息在调用内同步消费不留存, 不写 C 侧内存。
    unsafe {
        if fmt.is_null() {
            return;
        }
        let mut buf = [0u8; CSTR_MAX];
        let s = cstr_slice(fmt.cast::<u8>(), &mut buf);
        klog_output(LogLevel::Info, LogCategory::Boot, s);
    }
}

// SAFETY: FFI 导出函数，通过 C ABI 与外部代码互操作
#[unsafe(no_mangle)]
///
/// # Safety
///
/// `msg`/`fmt` 是指向以 NUL 结尾的 C 字符串的有效指针, 所在内存可由内核访问.
pub unsafe extern "C" fn klog_kern(fmt: *const i8) {
    // SAFETY: 类别 D (见上方单源段)。本处是 `klog_kern`: 级别 Info / 分类 Kernel,
    // `*const i8` 经 `cast::<u8>()` 只改元素符号性, 地址与字节值不变。
    // 空指针提前返回, 消息在调用内同步消费不留存, 不写 C 侧内存。
    unsafe {
        if fmt.is_null() {
            return;
        }
        let mut buf = [0u8; CSTR_MAX];
        let s = cstr_slice(fmt.cast::<u8>(), &mut buf);
        klog_output(LogLevel::Info, LogCategory::Kernel, s);
    }
}

// SAFETY: FFI 导出函数，通过 C ABI 与外部代码互操作
#[unsafe(no_mangle)]
///
/// # Safety
///
/// `msg`/`fmt` 是指向以 NUL 结尾的 C 字符串的有效指针, 所在内存可由内核访问.
pub unsafe extern "C" fn klog_syscall(fmt: *const i8) {
    // SAFETY: 类别 D (见上方单源段)。本处是 `klog_syscall`: 级别 Info / 分类 Syscall,
    // `*const i8` 经 `cast::<u8>()` 只改元素符号性, 地址与字节值不变。
    // 空指针提前返回, 消息在调用内同步消费不留存, 不写 C 侧内存。
    unsafe {
        if fmt.is_null() {
            return;
        }
        let mut buf = [0u8; CSTR_MAX];
        let s = cstr_slice(fmt.cast::<u8>(), &mut buf);
        klog_output(LogLevel::Info, LogCategory::Syscall, s);
    }
}

// SAFETY: FFI 导出函数，通过 C ABI 与外部代码互操作
#[unsafe(no_mangle)]
///
/// # Safety
///
/// `msg`/`fmt` 是指向以 NUL 结尾的 C 字符串的有效指针, 所在内存可由内核访问.
pub unsafe extern "C" fn klog_info(fmt: *const i8) {
    // SAFETY: 类别 D (见上方单源段)。本处是 `klog_info`: 级别 Info / 分类 Kernel,
    // `*const i8` 经 `cast::<u8>()` 只改元素符号性, 地址与字节值不变。
    // 空指针提前返回, 消息在调用内同步消费不留存, 不写 C 侧内存。
    unsafe {
        if fmt.is_null() {
            return;
        }
        let mut buf = [0u8; CSTR_MAX];
        let s = cstr_slice(fmt.cast::<u8>(), &mut buf);
        klog_output(LogLevel::Info, LogCategory::Kernel, s);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// ㊸ 空指针路径仍返回静态哨兵, 不解引用.
    #[test]
    fn cstr_slice_null_returns_sentinel() {
        let mut buf = [0u8; CSTR_MAX];
        // SAFETY: 空指针由 cstr_slice 提前返回, 不解引用.
        let s = unsafe { cstr_slice(core::ptr::null(), &mut buf) };
        assert_eq!(s, &b"(null)"[..]);
    }

    /// ㊸ 正常路径: 内容拷进调用方缓冲, 返回值借自该缓冲而非伪造 `'static`.
    #[test]
    fn cstr_slice_copies_into_caller_buffer() {
        let mut buf = [0u8; CSTR_MAX];
        // SAFETY: 字面量是 NUL 结尾的本地数组, 生命周期覆盖本次调用.
        let s = unsafe { cstr_slice(b"hello\0".as_ptr(), &mut buf) };
        assert_eq!(s, &b"hello"[..]);
    }

    /// ㊸ 上限路径: 无 NUL 的超长缓冲在 CSTR_MAX 处截断, 不越界读.
    #[test]
    fn cstr_slice_reports_truncation_at_cap() {
        let unterminated = [b'a'; CSTR_MAX + 1];
        let mut buf = [0u8; CSTR_MAX];
        // SAFETY: 扫描上限 CSTR_MAX 不超过数组长度, 不越界读.
        let s = unsafe { cstr_slice(unterminated.as_ptr(), &mut buf) };
        assert_eq!(s, &b"(truncated)"[..]);
    }

    /// 回放切分: 多条完整行按序交付, 每行含行尾换行, 返回消耗到最后一行的末尾.
    #[test]
    fn emit_complete_lines_emits_each_line_in_order() {
        let expected: [&[u8]; 2] = [b"a\n", b"bb\n"];
        let mut n = 0usize;
        let mut matched = true;
        let consumed = emit_complete_lines(b"a\nbb\nccc", &mut |line| {
            matched &= n < expected.len() && line == expected[n];
            n += 1;
        });
        assert_eq!(consumed, 5);
        assert_eq!(n, 2);
        assert!(matched, "交付的行内容或次序与期望不符");
    }

    /// 回放切分: 尾部半行不交付, 下一轮从半行起点续读 (块边界不吞行).
    #[test]
    fn emit_complete_lines_leaves_partial_tail_for_next_round() {
        let mut n = 0usize;
        let mut first_is_a = false;
        let consumed = emit_complete_lines(b"a\npar", &mut |line| {
            first_is_a = line == b"a\n";
            n += 1;
        });
        assert_eq!(consumed, 2);
        assert_eq!(n, 1);
        assert!(first_is_a, "首行应为完整行 `a\\n`");
    }

    /// 回放切分: 整块无换行 (最旧一行被覆盖截断) 时不交付任何行, 消耗为 0.
    #[test]
    fn emit_complete_lines_without_newline_emits_nothing() {
        let mut called = 0usize;
        let consumed = emit_complete_lines(b"truncated", &mut |_| called += 1);
        assert_eq!(consumed, 0);
        assert_eq!(called, 0);
    }

    /// 回放切分: 空快照不交付也不消耗.
    #[test]
    fn emit_complete_lines_empty_input_is_noop() {
        let mut called = 0usize;
        let consumed = emit_complete_lines(b"", &mut |_| called += 1);
        assert_eq!(consumed, 0);
        assert_eq!(called, 0);
    }
}
