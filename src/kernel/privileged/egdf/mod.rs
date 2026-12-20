#![deny(missing_docs)]
//! EGDF设备驱动框架 (EGDF Driver Framework) — **API 层**
//!
//! `Edgine` 的统一设备驱动模型 — 唯一的注册/发现/初始化/I/O 入口。
//! 本文件是 `Edgine` 的 **API 层**。
//!
//! ## 调用方契约
//! - `driver::infra::Driver` —— 驱动实现者
//! - `fs::egfs` —— 通过 `proto_block` 读块设备
//! - `fs::ramfs/devfs` —— 通过 `egdf_register_driver` 暴露设备节点
//! - `net::e1000/virtio` —— 通过 `proto_net` 注册网卡
//! - `proc::session` —— 通过 `user_driver` 暴露用户态驱动接口
//! - `host-tests` —— host 端设备测试桩
//!
//! ## 内部接口
//! - `proto_block/char/input/net` —— 协议族,函数指针表(类 Linux `struct ops`)
//! - `EGDF_DEVICES` —— 全局注册表,spinlock 保护
//!
//! ## 安全约束
//! - `egdf_register_*` 必须在启动早期单线程上下文调用
//! - B-02 起 `egdf_blk_read/write` 与批量入口可能睡眠等待请求队列,
//!   **只能在进程上下文调用**; 中断上下文直接返回 `Busy`. 调用方负责
//!   buffer 生命周期, 同步返回前不得释放或改写缓冲区
//! - 注册表锁只用于查找并克隆 `Arc<BlockHandle>`, 释放后才入队/调用驱动
//!
//! ## 性能特征
//! - 注册表: `Vec<EGDFDevice>` + spinlock,O(N) 查找(N ≤ 64)
//! - 协议调用: 静态分发,无 vtable 开销
//! - 块 I/O: 每设备 FIFO 队列 + 单 runner; `none` 策略不重排
//!
//! - **`EGDFProto`**: 设备协议分类 (Block/Char/Net/Input/Bus/Other)
//! - **`EGDFOps`**: 协议级 I/O 操作表 (函数指针, 零开销)
//! - **`EGDFDevice`**: 统一设备描述符 (含 I/O 能力)
//! - **`BlockDevice` trait**: 块设备统一接口 (推荐路径)
//! - **Driver trait**: 驱动运行时行为的接口契约 (`init/shutdown/is_ready`)
//! - **全局注册表**: `EGDF_DEVICES` 统一管理所有设备
//!
//! ## 架构
//!
//! ```text
//! egdf_register_driver("vga", EGDFProto::Char, None, None, vga_driver_box)
//!   ├── 创建 EGDFDevice 并存入 EGDF_DEVICES
//!   ├── 调用 Driver::init() → 设置 state = Ready
//!   └── 返回 device id
//!
//! egdf_register_block_dev("ata0", None, None, &mut block_dev)
//!   ├── 创建 EGDFDevice + Arc<BlockHandle> (驱动互斥 + 能力快照)
//!   ├── 单盘建立 BlockQueue; 复合设备不建队列, 走父驱动串行门
//!   └── 0 unsafe
//!
//! egdf_blk_read(drive_idx, sector, buf)
//!   ├── EGDF_DEVICES 锁内查找并克隆 Arc, 释放锁
//!   ├── BlockHandle 入队 → 首个提交者 runner 在队列锁外调用驱动
//!   └── 其他提交者在 BlockCompletion 上睡眠等待完成
//! ```

use super::driver::Driver;
use crate::privileged::error::{KernelError, KernelResult};
use crate::privileged::sync::IrqSpinLock as Mutex;
use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};

use block_queue::BlockHandle;

// ── 协议模块 ──
/// 块设备请求队列、完成等待与驱动句柄 (B-02).
pub mod block_queue;
/// 复合块设备 (RAID0 条带 / RAID1 镜像) 的探测与注册.
pub mod composite;
pub mod devtree;
pub mod proto_block;

// devtree 公共接口 re-export — 避免跨子系统直接访问 egdf::devtree 内部
pub use devtree::*;
pub mod proto_char;
pub mod proto_input;
pub mod proto_net;
/// 用户态设备驱动接口: 设备节点绑定/解绑与 MMIO 映射/解除.
pub mod user_driver;

/// EGDF 用户态驱动 E2E 测试设备（仅 `egdf-testdev` feature + x86_64）.
#[cfg(all(feature = "egdf-testdev", target_arch = "x86_64"))]
pub mod testdev;

// composite 公共接口 re-export — 避免跨子系统直接访问 egdf::composite 内部
pub use composite::devtree_probe_composites;

// firmware 公共接口 re-export — 避免跨子系统直接访问 egdf::firmware 内部
pub use firmware::*;

// proto_net 公共接口 re-export — 避免跨子系统直接访问 egdf::proto_net 内部
pub use proto_net::NetOps;

// proto_char/proto_input 公共接口 re-export — 避免跨子系统直接访问 egdf::proto_char/proto_input 内部
pub use proto_char::CharOps;
pub use proto_input::InputOps;

// proto_block 公共接口 re-export
pub use proto_block::register_block_device;
/// 设备固件 blob 的加载、绑定与查询.
pub mod firmware;

// ── BlockDevice Trait (设备框架层定义, driver::block re-export) ──

/// EGDF 块设备固定扇区大小.
const BLOCK_SECTOR_SIZE: usize = 512;

/// 批量块请求的操作类型 (B-04).
///
/// 与队列内部 `BlockOp` 分列, 避免把队列策略细节暴露给驱动; 驱动只需要
/// 知道读/写/屏障三种动作.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BlockBatchOp {
    /// 读.
    Read,
    /// 写.
    Write,
    /// 持久化屏障.
    Flush,
}

/// 一次批量下发中的单个请求 (B-04).
///
/// `buf_addr`/`buf_len` 由同步调用者的栈帧或堆对象保活到
/// [`BlockDevice::blk_execute_batch`] 返回; 驱动不得在批量返回后继续引用.
/// `result` 由驱动回填 (0 或负 errno).
#[derive(Clone, Copy, Debug)]
pub struct BlockBatchRequest {
    /// 操作类型.
    pub op: BlockBatchOp,
    /// 起始 LBA.
    pub lba: u64,
    /// 扇区数.
    pub sectors: u32,
    /// 缓冲区地址.
    pub buf_addr: usize,
    /// 缓冲区字节数.
    pub buf_len: usize,
    /// 驱动回填的结果.
    pub result: i32,
}

impl BlockBatchRequest {
    /// 构造一个结果未定的批量请求.
    #[must_use]
    pub fn new(op: BlockBatchOp, lba: u64, sectors: u32, buf_addr: usize, buf_len: usize) -> Self {
        Self {
            op,
            lba,
            sectors,
            buf_addr,
            buf_len,
            result: 0,
        }
    }
}

/// 已下发但尚未收尾的批量执行等待句柄.
///
/// 驱动在 [`BlockDevice::blk_batch_begin`] 中返回本句柄时, 表示命令已
/// 下发、结果尚未回填; 调用方必须在**释放驱动互斥槽**后调用
/// [`BlockBatchWait::wait`], 再调用 [`BlockBatchWait::finish`]. 队列单 runner
/// 保证同一设备不会并发收尾, 驱动实现负责自己的内部串行化.
pub struct BlockBatchWait {
    /// 驱动私有的等待/收尾实现.
    state: Box<dyn BlockBatchWaitState>,
}

impl BlockBatchWait {
    /// 用驱动私有的等待状态构造句柄.
    #[must_use]
    pub fn new(state: Box<dyn BlockBatchWaitState>) -> Self {
        Self { state }
    }

    /// 在驱动锁外等待批完成; `true` 表示超时前完成.
    pub fn wait(&mut self) -> bool {
        self.state.wait()
    }

    /// 重新取得驱动锁后收尾: 校验错误、拷贝读数据并回填 `result`.
    pub fn finish(mut self, requests: &mut [BlockBatchRequest], completed: bool) {
        self.state.finish(requests, completed);
    }
}

/// [`BlockBatchWait`] 的驱动私有状态.
///
/// 实现者只能持有驱动私有数据 (例如 AHCI 的 DMA bounce buffer 与 tag 位图),
/// 不得在 `wait`/`finish` 中访问已释放的调用方缓冲区.
pub trait BlockBatchWaitState: Send {
    /// 在驱动锁外等待完成.
    fn wait(&mut self) -> bool;
    /// 收尾并回填请求结果.
    fn finish(&mut self, requests: &mut [BlockBatchRequest], completed: bool);
}

/// 块设备统一接口, 由所有存储驱动实现.
///
/// 定义在 egdf (设备框架) 而非 driver (具体驱动), 因为:
/// - egdf 是设备框架, 负责定义设备协议
/// - driver 是具体驱动实现, 实现 egdf 定义的 trait
/// - 消除 egdf→driver 循环依赖
///
/// ## 批量契约
///
/// `blk_read` / `blk_write` 只处理一个 512 字节扇区; 多扇区必须走
/// `blk_read_multi` / `blk_write_multi`. 批量缓冲区长度必须是 512 的整数倍,
/// 扇区数不得超过 [`BlockDevice::blk_max_sectors`] 的返回值; 违反任一条返回
/// `-EINVAL`. 默认实现按扇区循环调用单扇区接口; 调用方超过上限时应先按
/// `blk_max_sectors` 分块 ([`egdf_blk_read_sectors`] / [`egdf_blk_write_sectors`]
/// 已如此), 未覆盖批量方法的旧驱动仍可通过 EGDF 工作.
pub trait BlockDevice: Send + Sync {
    /// 从指定扇区读取一个 512 字节扇区; 返回 0 成功, 负 errno 失败.
    fn blk_read(&mut self, sector: u64, buf: &mut [u8]) -> i32;
    /// 将一个 512 字节扇区写入指定扇区; 返回 0 成功, 负 errno 失败.
    fn blk_write(&mut self, sector: u64, buf: &[u8]) -> i32;
    /// 返回单次批量请求允许的最大扇区数.
    ///
    /// 默认 1 表示驱动尚未声明批量能力; 覆盖 `blk_read_multi` /
    /// `blk_write_multi` 的驱动必须同时覆盖本方法.
    fn blk_max_sectors(&self) -> u16 {
        1
    }
    /// 从指定扇区读取多个连续扇区; 返回 0 成功, 负 errno 失败.
    ///
    /// 默认按 512 字节循环调用 [`BlockDevice::blk_read`]. `buf.len()` 必须是
    /// 512 的整数倍, 且扇区数不得超过 `blk_max_sectors()`.
    fn blk_read_multi(&mut self, sector: u64, buf: &mut [u8]) -> i32 {
        let count = match checked_sector_count(buf.len(), self.blk_max_sectors()) {
            Ok(count) => count,
            Err(err) => return err.as_i32(),
        };
        if sector.checked_add(count as u64).is_none() {
            return KernelError::InvalidArgument.as_i32();
        }
        for i in 0..count {
            let offset = i * BLOCK_SECTOR_SIZE;
            let rc = self.blk_read(
                sector + i as u64,
                &mut buf[offset..offset + BLOCK_SECTOR_SIZE],
            );
            if rc != 0 {
                return rc;
            }
        }
        0
    }
    /// 将多个连续扇区写入指定扇区; 返回 0 成功, 负 errno 失败.
    ///
    /// 默认按 512 字节循环调用 [`BlockDevice::blk_write`]. 校验规则同
    /// [`BlockDevice::blk_read_multi`].
    fn blk_write_multi(&mut self, sector: u64, buf: &[u8]) -> i32 {
        let count = match checked_sector_count(buf.len(), self.blk_max_sectors()) {
            Ok(count) => count,
            Err(err) => return err.as_i32(),
        };
        if sector.checked_add(count as u64).is_none() {
            return KernelError::InvalidArgument.as_i32();
        }
        for i in 0..count {
            let offset = i * BLOCK_SECTOR_SIZE;
            let rc = self.blk_write(sector + i as u64, &buf[offset..offset + BLOCK_SECTOR_SIZE]);
            if rc != 0 {
                return rc;
            }
        }
        0
    }
    /// 返回设备可同时接纳的未完成请求数 (队列深度).
    ///
    /// 默认 1 表示驱动只支持单命令在飞; B-04 的 AHCI NCQ 在能力探测通过
    /// 后返回实际队列深度 (≤ 32). 该值在注册时只读一次, 用于固定块层
    /// 批量派发上限, 不在 I/O 路径查询.
    fn blk_queue_depth(&self) -> u16 {
        1
    }
    /// 下发一批请求, 返回可跨驱动锁等待的句柄 (B-04.1).
    ///
    /// 默认实现直接调用 [`BlockDevice::blk_execute_batch`] 并返回 `None`
    /// (同步完成/已回填). 支持完成中断的驱动可覆盖本方法: 在锁内下发命令
    /// 后返回 [`BlockBatchWait`], 由块层在驱动锁外等待并收尾.
    ///
    /// # Safety
    ///
    /// 同 [`BlockDevice::blk_execute_batch`]: 每个 `buf_addr`/`buf_len`
    /// 区间必须活到句柄 `finish` 返回.
    fn blk_batch_begin(&mut self, requests: &mut [BlockBatchRequest]) -> Option<BlockBatchWait> {
        self.blk_execute_batch(requests);
        None
    }

    /// 批量执行若干请求 (B-04).
    ///
    /// 驱动可在一次调用中把多个请求下发到硬件并等待完成; 返回时每个
    /// 元素的 `result` 必须已回填. 默认实现按请求顺序复用单请求入口,
    /// 未覆盖本方法的驱动仍保持原有语义.
    ///
    /// # Safety
    ///
    /// 调用方保证每个 `buf_addr`/`buf_len` 指向的区间在本方法返回前
    /// 有效; 读请求区间可写, 写请求区间只读.
    fn blk_execute_batch(&mut self, requests: &mut [BlockBatchRequest]) {
        for request in requests {
            request.result = match request.op {
                BlockBatchOp::Flush => self.blk_flush(),
                BlockBatchOp::Read if request.sectors == 1 => {
                    // SAFETY: 读路径: BlockHandle::submit 已校验 buf_len 覆盖
                    // sectors*512, 且该可写区间在完成前由本请求独占.
                    let buf = unsafe {
                        core::slice::from_raw_parts_mut(
                            request.buf_addr as *mut u8,
                            request.buf_len,
                        )
                    };
                    self.blk_read(request.lba, buf)
                }
                BlockBatchOp::Write if request.sectors == 1 => {
                    // SAFETY: 写路径: BlockHandle::submit 已校验 buf_len 覆盖
                    // sectors*512, 且该只读区间在完成前由本请求独占.
                    let buf = unsafe {
                        core::slice::from_raw_parts(request.buf_addr as *const u8, request.buf_len)
                    };
                    self.blk_write(request.lba, buf)
                }
                BlockBatchOp::Read => {
                    // SAFETY: 多扇区读: BlockHandle::submit 已校验 buf_len 覆盖
                    // sectors*512, 且该可写区间在完成前由本请求独占.
                    let buf = unsafe {
                        core::slice::from_raw_parts_mut(
                            request.buf_addr as *mut u8,
                            request.buf_len,
                        )
                    };
                    self.blk_read_multi(request.lba, buf)
                }
                BlockBatchOp::Write => {
                    // SAFETY: 多扇区写: BlockHandle::submit 已校验 buf_len 覆盖
                    // sectors*512, 且该只读区间在完成前由本请求独占.
                    let buf = unsafe {
                        core::slice::from_raw_parts(request.buf_addr as *const u8, request.buf_len)
                    };
                    self.blk_write_multi(request.lba, buf)
                }
            };
        }
    }
    /// 返回块设备当前是否存在 (就绪可访问).
    fn blk_is_present(&self) -> bool;
    /// 返回块设备的总扇区数.
    fn blk_total_sectors(&self) -> u64;
    /// 是否为 EGDF 复合设备 (RAID0/RAID1).
    ///
    /// 复合设备不建立自己的调度队列: 其 `blk_read/blk_write` 在 EGDF
    /// 入口直接执行, 向下拆分后由子盘各自入队 (B-00 路线②).
    fn blk_is_composite(&self) -> bool {
        false
    }
    /// 是否为旋转介质 (机械盘).
    ///
    /// 默认 `false`; ATA/AHCI 按 IDENTIFY word 217 覆盖. 该能力在注册时
    /// 只读一次, 用于固定 `deadline` / `none` 策略, 不在 I/O 路径查询.
    fn blk_is_rotational(&self) -> bool {
        false
    }
    /// 持久化屏障; 默认视为设备无易失缓存, 成功返回 0.
    ///
    /// 块层 `Flush` 请求负责队列屏障顺序; 驱动若存在易失写缓存, 必须
    /// 覆盖本方法并在此真正下发 FLUSH CACHE.
    fn blk_flush(&mut self) -> i32 {
        0
    }
}

/// 校验批量缓冲区长度并返回扇区数.
fn checked_sector_count(len: usize, max_sectors: u16) -> Result<usize, KernelError> {
    if len == 0 || !len.is_multiple_of(BLOCK_SECTOR_SIZE) {
        return Err(KernelError::InvalidArgument);
    }
    let count = len / BLOCK_SECTOR_SIZE;
    if count > usize::from(max_sectors) {
        return Err(KernelError::InvalidArgument);
    }
    Ok(count)
}

// ── 协议类型 ──

/// 设备协议分类 (块/字符/网络/输入/总线/其他).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EGDFProto {
    /// 块设备 (按扇区读写).
    Block,
    /// 字符设备 (字节流读写).
    Char,
    /// 网络设备.
    Net,
    /// 输入设备 (键盘/鼠标等).
    Input,
    /// 总线桥 (platform/PCI host bridge).
    Bus,
    /// 其他未归类设备.
    Other,
}

impl EGDFProto {
    /// 返回协议类别的短名称 (`block` / `char` / `net` / `input` / `bus` / `other`).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Block => "block",
            Self::Char => "char",
            Self::Net => "net",
            Self::Input => "input",
            Self::Bus => "bus",
            Self::Other => "other",
        }
    }
}

impl From<super::driver::DeviceType> for EGDFProto {
    fn from(dt: super::driver::DeviceType) -> Self {
        match dt {
            super::driver::DeviceType::Block => Self::Block,
            super::driver::DeviceType::Char => Self::Char,
            super::driver::DeviceType::Network => Self::Net,
            super::driver::DeviceType::Input => Self::Input,
            super::driver::DeviceType::Bus => Self::Bus,
            super::driver::DeviceType::Other => Self::Other,
        }
    }
}

// ── 设备状态 ──

/// 设备生命周期状态.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceState {
    /// 尚未初始化.
    Uninit,
    /// 正在探测.
    Probing,
    /// 就绪可用.
    Ready,
    /// 初始化或运行失败.
    Failed,
    /// 已移除 (墓碑状态, 索引保留但 I/O 拒绝).
    Removed,
}

// ── I/O 操作表 ──

/// 协议级 I/O 操作表 (联合体, 按协议类型取对应变体)
pub enum EGDFOps {
    /// 字符设备操作表.
    Char(&'static proto_char::CharOps),
    /// 网络设备操作表.
    Net(&'static proto_net::NetOps),
    /// 输入设备操作表.
    Input(&'static proto_input::InputOps),
}

// ── EGDFDevice ──

/// EGDF设备描述符
///
/// 每个设备在注册表中占用一个条目。`driver_data` 指向内核堆上
/// 的实际驱动结构体, `ops` 提供协议级 I/O 操作表 (Char/Net/Input).
pub struct EGDFDevice {
    /// 设备唯一 id (注册时自增分配).
    pub id: u32,
    /// 设备名 (注册期给定的静态字符串).
    pub name: &'static str,
    /// 设备协议类别.
    pub proto: EGDFProto,
    /// 设备生命周期状态.
    pub state: DeviceState,
    /// MMIO/PIO 基址.
    pub io_base: Option<u64>,
    /// 中断号.
    pub irq: Option<u8>,
    /// 驱动私有数据裸指针 (生命周期由 `driver_owned` 决定).
    pub driver_data: *mut u8,
    /// 驱动所有权标记: `true` 表示 `driver_data` 指向 EGDF 自有的 `DriverObject`
    /// (经 `egdf_register_driver` / `egdf_register_driver_with_ops` 注册),
    /// 由 EGDF 负责 `init`/`shutdown`/`drop`; `false` 表示 `driver_data` 为调用方
    /// 自持的裸驱动指针 (经 `egdf_register` / `egdf_register_with_ops` 注册),
    /// EGDF 不管理其生命周期 (避免 `driver_from_obj` 类型混淆)。
    pub driver_owned: bool,
    /// 协议级 I/O 操作表 (未注册时为空).
    pub ops: Option<EGDFOps>,
    /// 块设备句柄.
    ///
    /// 当 `proto == EGDFProto::Block` 且驱动通过 `register_block_device`
    /// 注册时由本字段承载. 句柄内含驱动互斥、请求队列与能力快照;
    /// `egdf_blk_read/write` 只在 `EGDF_DEVICES` 锁内克隆 `Arc`, 释放
    /// 注册表锁后才入队或调用驱动. 复合设备句柄不建立队列.
    pub block: Option<Arc<BlockHandle>>,
}

// SAFETY: EGDFDevice 含裸指针 `driver_data: *mut u8` (故 auto Send/Sync 不成立).
// `driver_data` 不拥有内存, 所有权按 `driver_owned` 区分: true 时指向 EGDF 自有的
// `DriverObject`, false 时由注册方自持. 该指针只在 `EGDF_DEVICES`
// (IrqSpinLock) 锁内经 `driver_as_mut` / `driver_as_ref` / `driver_from_obj`
// 解引用, 锁外不复制别名. `block` 是 `Arc<BlockHandle>`, 内部用驱动互斥与
// 队列状态保证互斥, 锁外克隆/使用安全.
unsafe impl Send for EGDFDevice {}
// SAFETY: 同 Send 依据: 设备条目只存在于 `EGDF_DEVICES` (IrqSpinLock<Vec<EGDFDevice>>),
// 读改均需 `lock()` 独占借出 (持锁期间本核中断屏蔽); 全仓没有返回 `&EGDFDevice` 的入口,
// `egdf_with_device*` 只在锁内给出 `&mut EGDFDevice`.
unsafe impl Sync for EGDFDevice {}

impl EGDFDevice {
    #[inline]
    ///
    /// # Safety
    ///
    /// `self.driver_data` 由注册入口 (`egdf_register` / `egdf_register_with_ops` 的
    /// `driver_data` 形参) 传入. 调用方必须保证 `T` 与注册时传入的具体类型一致,
    /// 且该值已初始化、按 `T` 的对齐要求对齐、在借用期间存活.
    #[must_use]
    pub unsafe fn driver_as_mut<T>(&mut self) -> &mut T {
        // SAFETY: driver_data 是类型擦除的 *mut u8, 由注册入口 (egdf_register /
        // egdf_register_with_ops) 的调用方传入, EGDF 不校验其指向的具体类型;
        // 故 T 必须与注册时写入的实际类型一致, 且该值已初始化、按 T 的对齐要求
        // 对齐、在借用期间存活 (driver_owned=false 时内存由驱动方管理).
        // 返回的 &mut T 生命周期绑定 &mut self, 调用方不得同时持有第二个可变借用;
        // EGDF_DEVICES 锁只保护注册表 Vec, 不保护指针所指对象, 跨核互斥须由驱动
        // 自身的锁保证. 本函数当前全仓零调用方.
        unsafe { &mut *self.driver_data.cast::<T>() }
    }

    #[inline]
    ///
    /// # Safety
    ///
    /// `self.driver_data` 由注册入口 (`egdf_register` / `egdf_register_with_ops` 的
    /// `driver_data` 形参) 传入. 调用方必须保证 `T` 与注册时传入的具体类型一致,
    /// 且该值在借用期间不被任何 `&mut` 别名改写.
    #[must_use]
    pub unsafe fn driver_as_ref<T>(&self) -> &T {
        // SAFETY: 同 driver_as_mut 的类型/对齐/存活契约 (driver_data 由注册入口
        // 调用方传入, EGDF 不做类型校验), 区别是本处只产生 &T 共享借用: 要求该值
        // 在借用期间不被任何 &mut 别名改写, 且 T 与注册时的实际类型一致.
        // EGDF_DEVICES 锁不保护指针所指对象. 本函数当前全仓零调用方.
        unsafe { &*(self.driver_data as *const T) }
    }

    /// 取字符设备操作表; 非字符设备返回 `None`.
    #[must_use]
    pub fn char_ops(&self) -> Option<&'static proto_char::CharOps> {
        match &self.ops {
            Some(EGDFOps::Char(ops)) => Some(ops),
            _ => None,
        }
    }

    /// 取网络设备操作表; 非网络设备返回 `None`.
    #[must_use]
    pub fn net_ops(&self) -> Option<&'static proto_net::NetOps> {
        match &self.ops {
            Some(EGDFOps::Net(ops)) => Some(ops),
            _ => None,
        }
    }

    /// 取输入设备操作表; 非输入设备返回 `None`.
    #[must_use]
    pub fn input_ops(&self) -> Option<&'static proto_input::InputOps> {
        match &self.ops {
            Some(EGDFOps::Input(ops)) => Some(ops),
            _ => None,
        }
    }
}

// ── 全局注册表 ──

mod block_io;
mod char_io;
mod driver;
mod registry;

use block_io::checked_block_bytes;
#[cfg(feature = "ahci-qd-probe")]
pub use block_io::egdf_blk_qd_probe;
pub use block_io::{
    egdf_blk_count, egdf_blk_drives, egdf_blk_flush, egdf_blk_info, egdf_blk_is_present,
    egdf_blk_is_removed, egdf_blk_name, egdf_blk_outstanding, egdf_blk_read, egdf_blk_read_sectors,
    egdf_blk_total_sectors, egdf_blk_write, egdf_blk_write_sectors, egdf_char_write,
};
pub use char_io::{box_to_raw, egdf_char_read, egdf_input_has_data, egdf_input_read};
pub use driver::{
    egdf_init_all, egdf_register_driver, egdf_register_driver_with_ops, egdf_shutdown_all,
};
pub use registry::{
    EGDF_DEVICES, egdf_count, egdf_count_by_proto, egdf_find_by_id, egdf_find_by_name,
    egdf_find_by_proto, egdf_find_net_device, egdf_list, egdf_register, egdf_register_block_dev,
    egdf_register_with_ops, egdf_set_register_callback, egdf_set_state, egdf_unregister,
    egdf_unregister_block, egdf_with_device, egdf_with_device_map,
};

#[cfg(test)]
mod tests;
