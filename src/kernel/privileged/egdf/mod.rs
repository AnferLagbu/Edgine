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

static NEXT_DEVICE_ID: AtomicU32 = AtomicU32::new(1);

/// 设备注册回调 — 可由 `DevFS` 订阅, 自动创建设备节点
/// E6-9b: EGDF→DevFS 桥接
static DEVICE_REGISTER_CALLBACK: Mutex<Option<fn(&EGDFDevice)>> = Mutex::new(None);

/// 设置设备注册回调 (由 `DevFS` 初始化时调用)
pub fn egdf_set_register_callback(cb: fn(&EGDFDevice)) {
    *DEVICE_REGISTER_CALLBACK.lock() = Some(cb);
}

/// 通知 `DevFS` 新设备已注册 (E6-9b)
///
/// 从 `EGDF_DEVICES` 中获取最后注册的设备并调用回调。
/// 这样避免 `EGDFDevice` 的 move 问题。
fn notify_last_registered() {
    let cb = DEVICE_REGISTER_CALLBACK.lock();
    if let Some(f) = *cb {
        let devices = EGDF_DEVICES.lock();
        if let Some(dev) = devices.last() {
            f(dev);
        }
    }
}

/// 为新注册设备补建设备树节点（DP-3 生产接线）.
///
/// 根未初始化时（早期探测或 `kernel_test` 未走启动编排）静默跳过；节点缺失
/// 不应阻断设备注册本身。节点默认不允许用户态驱动接管，只有驱动显式
/// `devtree_set_user_driver_capable` 后才可 bind。
fn attach_devtree_node(
    name: &'static str,
    proto: EGDFProto,
    device_id: u32,
    io_base: Option<u64>,
    irq: Option<u8>,
    state: DeviceState,
) {
    if devtree::devtree_root_id() == 0 {
        return;
    }
    let _ = devtree::devtree_create_device_node(name, proto, device_id, io_base, irq, state);
}

/// 全局设备注册表 (spinlock 保护, 按注册次序排列).
pub static EGDF_DEVICES: Mutex<Vec<EGDFDevice>> = Mutex::new(Vec::new());

// ── 注册函数 ──

/// 注册一个由调用方自持裸驱动指针的设备 (不含 I/O 操作表), 返回新设备 id.
pub fn egdf_register(
    name: &'static str,
    proto: EGDFProto,
    io_base: Option<u64>,
    irq: Option<u8>,
    driver_data: *mut u8,
) -> u32 {
    let id = NEXT_DEVICE_ID.fetch_add(1, Ordering::Relaxed);
    let dev = EGDFDevice {
        id,
        name,
        proto,
        state: DeviceState::Ready,
        io_base,
        irq,
        driver_data,
        driver_owned: false,
        ops: None,
        block: None,
    };
    {
        let mut devices = EGDF_DEVICES.lock();
        devices.push(dev);
    }
    // E6-9b: 通知 DevFS 创建设备节点 (从注册表获取引用)
    notify_last_registered();
    attach_devtree_node(name, proto, id, io_base, irq, DeviceState::Ready);
    id
}

/// 注册带 I/O 操作表的设备
///
/// 这是推荐的注册方式, 使设备同时具备发现和 I/O 能力。
pub fn egdf_register_with_ops(
    name: &'static str,
    proto: EGDFProto,
    io_base: Option<u64>,
    irq: Option<u8>,
    driver_data: *mut u8,
    ops: EGDFOps,
) -> u32 {
    let id = NEXT_DEVICE_ID.fetch_add(1, Ordering::Relaxed);
    let dev = EGDFDevice {
        id,
        name,
        proto,
        state: DeviceState::Ready,
        io_base,
        irq,
        driver_data,
        driver_owned: false,
        ops: Some(ops),
        block: None,
    };
    {
        let mut devices = EGDF_DEVICES.lock();
        devices.push(dev);
    }
    notify_last_registered();
    attach_devtree_node(name, proto, id, io_base, irq, DeviceState::Ready);
    id
}

/// 注册块设备 (直接传 `&'static mut dyn BlockDevice`)
///
/// 优势:
/// - 0 unsafe (`egdf_blk_read/write` 经 [`BlockHandle`] trait dispatch)
/// - 类型安全 (驱动方必须实现 `BlockDevice` trait, 编译期检查)
///
/// # 生命周期
///
/// `dev` 必须是 `'static` (即 `Box::leak` 或静态分配). 注册时由
/// [`BlockHandle`] 接管引用; 设备移除时 `egdf_unregister_block` 先摘除
/// 注册表句柄并失败队列中的待执行请求, 在飞请求由 `Arc` 保活到驱动返回.
///
/// # Mutability 原因
///
/// `BlockDevice::blk_read/blk_write` 需要 `&mut self`, 故用 `&'static mut` 而非 `&'static`.
/// 句柄内用驱动互斥 (`BLOCK_DRIVER.block_driver`) 串行化访问, 不存在数据竞争.
pub fn egdf_register_block_dev(
    name: &'static str,
    io_base: Option<u64>,
    irq: Option<u8>,
    dev: &'static mut dyn BlockDevice,
) -> u32 {
    let id = NEXT_DEVICE_ID.fetch_add(1, Ordering::Relaxed);
    let block = Arc::new(BlockHandle::new(dev));
    let egdf_dev = EGDFDevice {
        id,
        name,
        proto: EGDFProto::Block,
        state: DeviceState::Ready,
        io_base,
        irq,
        driver_data: core::ptr::null_mut(), // 块设备走 block 句柄
        driver_owned: false,
        ops: None, // 块设备走 block 句柄
        block: Some(block),
    };
    let idx;
    {
        let mut devices = EGDF_DEVICES.lock();
        idx = crate::privileged::glue::low_u32_from_usize(devices.len());
        devices.push(egdf_dev);
    }
    notify_last_registered();
    attach_devtree_node(name, EGDFProto::Block, id, io_base, irq, DeviceState::Ready);
    idx
}

// ── 查找函数 ──

/// 按设备 id 查找其在 `EGDF_DEVICES` 中的下标.
pub fn egdf_find_by_id(id: u32) -> Option<usize> {
    EGDF_DEVICES.lock().iter().position(|d| d.id == id)
}

/// 按设备名查找其在 `EGDF_DEVICES` 中的下标.
pub fn egdf_find_by_name(name: &str) -> Option<usize> {
    EGDF_DEVICES.lock().iter().position(|d| d.name == name)
}

/// 按协议类型查找首个匹配设备在 `EGDF_DEVICES` 中的下标.
pub fn egdf_find_by_proto(proto: EGDFProto) -> Option<usize> {
    EGDF_DEVICES.lock().iter().position(|d| d.proto == proto)
}

/// 列出所有设备的 (id, 名称, 协议, 状态) 摘要.
pub fn egdf_list() -> Vec<(u32, &'static str, EGDFProto, DeviceState)> {
    EGDF_DEVICES
        .lock()
        .iter()
        .map(|d| (d.id, d.name, d.proto, d.state))
        .collect()
}

/// 返回已注册设备总数.
pub fn egdf_count() -> usize {
    EGDF_DEVICES.lock().len()
}

/// 返回指定协议类型的设备数量.
pub fn egdf_count_by_proto(proto: EGDFProto) -> usize {
    EGDF_DEVICES
        .lock()
        .iter()
        .filter(|d| d.proto == proto)
        .count()
}

/// 查找第一个网络设备, 返回其 `NetOps` + `driver_data` + MAC 地址
///
/// 供 `smoltcp_impl` 使用——协议栈不关心具体驱动类型, 只需要
/// 四个函数指针 (`send/recv/get_mac/irq`) 和 `driver_data`。
pub fn egdf_find_net_device() -> Option<(
    &'static crate::privileged::egdf::proto_net::NetOps,
    *mut u8,
    [u8; 6],
)> {
    let devices = EGDF_DEVICES.lock();
    for dev in devices.iter() {
        if dev.proto != EGDFProto::Net {
            continue;
        }
        if dev.state != DeviceState::Ready {
            continue;
        }
        if let Some(EGDFOps::Net(net_ops)) = &dev.ops {
            let mut mac = [0u8; 6];
            net_ops.get_mac(dev.driver_data, &mut mac);
            return Some((net_ops, dev.driver_data, mac));
        }
    }
    None
}

/// 以可变引用访问指定 id 的设备并对其执行闭包 (设备不存在时不执行).
pub fn egdf_with_device<F>(id: u32, f: F)
where
    F: FnOnce(&mut EGDFDevice),
{
    let mut devices = EGDF_DEVICES.lock();
    if let Some(dev) = devices.iter_mut().find(|d| d.id == id) {
        f(dev);
    }
}

/// 以可变引用访问指定 id 的设备并返回闭包结果 (设备不存在时返回 `None`).
pub fn egdf_with_device_map<T, F>(id: u32, f: F) -> Option<T>
where
    F: FnOnce(&mut EGDFDevice) -> T,
{
    let mut devices = EGDF_DEVICES.lock();
    devices.iter_mut().find(|d| d.id == id).map(f)
}

/// 从注册表移除指定 id 的设备, 返回其 `driver_data` 裸指针 (不存在时返回 `None`).
///
/// 若条目携带块设备句柄, 在释放注册表锁后移除其请求队列: 待执行请求以
/// `Busy` 完成并唤醒等待者; 在飞请求由调用方持有的 `Arc` 保活到返回.
pub fn egdf_unregister(id: u32) -> Option<*mut u8> {
    let (driver_data, block) = {
        let mut devices = EGDF_DEVICES.lock();
        let pos = devices.iter().position(|d| d.id == id)?;
        let dev = devices.remove(pos);
        (dev.driver_data, dev.block)
    };
    if let Some(block) = block {
        block.remove();
    }
    Some(driver_data)
}

/// 注销块设备 (墓碑语义, 热插拔移除路径专用)。
///
/// `drive` 是设备在 `EGDF_DEVICES` 中的索引。热插拔移除时**不物理删除**
/// 条目, 而是将其标记为 `DeviceState::Removed` 并摘除块设备句柄:
/// 物理删除会使后续设备的索引整体前移, 导致已下发到上层 (如 EGFS vdev
/// 映射) 的 `drive` 句柄指向错误设备。墓碑保持索引稳定, 后续 I/O 因状态
/// 非 `Ready` 而安全失败 (`egdf_blk_read/write` 返回 `Busy`)。
///
/// 队列移除在注册表锁外执行: 所有待执行请求以 `Busy` 完成并唤醒等待者;
/// 已进入驱动的在飞请求由 `Arc<BlockHandle>` 保活, 返回实际驱动结果。
/// 移除后 `egdf_blk_outstanding` 不再能看到已摘除句柄的在飞计数。
///
/// 返回 `true` 表示该索引处存在块设备且已成功标记移除; 索引越界 / 非块
/// 设备 / 已移除时返回 `false`。
pub fn egdf_unregister_block(drive: u8) -> bool {
    let block = {
        let mut devices = EGDF_DEVICES.lock();
        let idx = drive as usize;
        if idx >= devices.len() {
            return false;
        }
        let dev = &mut devices[idx];
        if dev.proto != EGDFProto::Block || dev.state == DeviceState::Removed {
            return false;
        }
        dev.state = DeviceState::Removed;
        dev.block.take()
    };
    // 队列移除在注册表锁外完成: 标记 removed、失败所有待执行请求并唤醒等待者.
    // 在飞请求由 Arc 句柄保活, 驱动返回后按实际结果完成.
    if let Some(block) = block {
        block.remove();
    }
    true
}

/// 设置指定 id 设备的生命周期状态.
///
/// 将块设备置为 `Removed` 时, 在释放注册表锁后失败其请求队列中的待执行
/// 请求; 这与 [`egdf_unregister_block`] 的墓碑语义一致, 但保留条目.
pub fn egdf_set_state(id: u32, state: DeviceState) {
    let block = {
        let mut devices = EGDF_DEVICES.lock();
        let Some(dev) = devices.iter_mut().find(|d| d.id == id) else {
            return;
        };
        dev.state = state;
        if state == DeviceState::Removed {
            dev.block.clone()
        } else {
            None
        }
    };
    if let Some(block) = block {
        block.remove();
    }
}

// ── 块设备 I/O (统一入口, 替代 block::hdd_*) ──

/// 在 `EGDF_DEVICES` 锁内查找块设备句柄; 返回后注册表锁已释放.
///
/// 错误口径与旧入口对齐:
/// - drive 越界 / 非块设备: `Io`;
/// - 设备已墓碑化: `Busy`;
/// - Block 条目缺少句柄: `NotSupported`.
fn lookup_block_handle(drive: u8) -> KernelResult<Arc<BlockHandle>> {
    let devices = EGDF_DEVICES.lock();
    let idx = drive as usize;
    if idx >= devices.len() {
        return Err(KernelError::Io);
    }
    let dev = &devices[idx];
    if dev.proto != EGDFProto::Block {
        return Err(KernelError::Io);
    }
    if dev.state != DeviceState::Ready {
        return Err(KernelError::Busy);
    }
    dev.block.clone().ok_or(KernelError::NotSupported)
}

/// 把批量入口的 "缺少句柄" 映射为旧语义的 `Io` (其余错误原样保留).
fn lookup_block_handle_for_batch(drive: u8) -> KernelResult<Arc<BlockHandle>> {
    lookup_block_handle(drive).map_err(|error| {
        if error == KernelError::NotSupported {
            KernelError::Io
        } else {
            error
        }
    })
}

/// 通过 EGDF 读取块设备单个扇区.
///
/// `drive` 是设备在 `EGDF_DEVICES` 中的索引。仅对 `EGDFProto::Block`
/// 且携带块设备句柄的条目有效。`buf` 长度必须恰好为 512 字节; 多扇区
/// 读取使用 [`egdf_blk_read_sectors`]。
///
/// B-02 起同步块 I/O 可能睡眠等待队列轮次, 只能在进程上下文调用;
/// 中断上下文返回 `Busy` (不再在 `EGDF_DEVICES` 锁内直接做 I/O)。
///
/// 返回值遵循 POSIX 约定: `0` = 成功, `-errno` = 失败 (与
/// `privileged::error::KernelError` 对齐)。
pub fn egdf_blk_read(drive: u8, sector: u64, buf: &mut [u8]) -> i32 {
    if buf.len() != BLOCK_SECTOR_SIZE {
        return KernelError::InvalidArgument.as_i32();
    }
    let block = match lookup_block_handle(drive) {
        Ok(block) => block,
        Err(error) => return error.as_i32(),
    };
    block.read(sector, buf)
}

/// 通过 EGDF 写入块设备单个扇区.
///
/// 缓冲区契约同 [`egdf_blk_read`]: 长度必须恰好为 512 字节, 多扇区写入
/// 使用 [`egdf_blk_write_sectors`]。
#[must_use]
pub fn egdf_blk_write(drive: u8, sector: u64, buf: &[u8]) -> i32 {
    if buf.len() != BLOCK_SECTOR_SIZE {
        return KernelError::InvalidArgument.as_i32();
    }
    let block = match lookup_block_handle(drive) {
        Ok(block) => block,
        Err(error) => return error.as_i32(),
    };
    block.write(sector, buf)
}

/// 通过 EGDF 下发块设备持久化屏障.
///
/// 队列保证调用前已提交的写先完成, 且屏障完成前不放行其后提交的请求;
/// 是否真正下发设备 FLUSH 由 `BlockDevice::blk_flush` 决定.
#[must_use]
pub fn egdf_blk_flush(drive: u8) -> i32 {
    let block = match lookup_block_handle(drive) {
        Ok(block) => block,
        Err(error) => return error.as_i32(),
    };
    block.flush()
}

/// 通过 EGDF 连续读取多个扇区 (每扇区 512 字节)。
///
/// 查找句柄后立即释放 `EGDF_DEVICES` 锁, 再按 `BlockHandle::max_sectors()`
/// 分块提交请求并等待完成。设备在分块之间被墓碑化时, 后续块返回 `Busy`;
/// 已完成的块不会回滚, 与旧路径 "失败即停" 的可见前缀语义一致, 但不再
/// 保证整段读取在同一临界区内原子完成。
///
/// # Errors
/// `count` 为 0、`buf` 长度不是 512 的整数倍或不足以容纳 `count` 个扇区时
/// 返回 `InvalidArgument`; `drive` 越界 / 非块设备 / 缺少块设备实现时返回
/// `Io`; 设备处于非 `Ready` 状态 (已墓碑化) 或队列满时返回 `Busy`; 底层
/// 设备任一扇区读取失败时返回 `Io`。
pub fn egdf_blk_read_sectors(
    drive: u8,
    start: u64,
    count: u32,
    buf: &mut [u8],
) -> KernelResult<()> {
    let _ = checked_block_bytes(count, buf.len())?;
    if start.checked_add(u64::from(count)).is_none() {
        return Err(KernelError::InvalidArgument);
    }
    let block = lookup_block_handle_for_batch(drive)?;
    block.read_sectors(start, count, buf)
}

/// 通过 EGDF 连续写入多个扇区 (每扇区 512 字节)。
///
/// 语义与 [`egdf_blk_read_sectors`] 对称: 查找句柄后释放注册表锁, 再按
/// `BlockHandle::max_sectors()` 分块提交并等待。
///
/// # Errors
/// `count` 为 0、`buf` 长度不是 512 的整数倍或不足以提供 `count` 个扇区时
/// 返回 `InvalidArgument`; `drive` 越界 / 非块设备 / 缺少块设备实现时返回
/// `Io`; 设备处于非 `Ready` 状态 (已墓碑化) 或队列满时返回 `Busy`; 底层
/// 设备任一扇区写入失败时返回 `Io`。
pub fn egdf_blk_write_sectors(drive: u8, start: u64, count: u32, buf: &[u8]) -> KernelResult<()> {
    let _ = checked_block_bytes(count, buf.len())?;
    if start.checked_add(u64::from(count)).is_none() {
        return Err(KernelError::InvalidArgument);
    }
    let block = lookup_block_handle_for_batch(drive)?;
    block.write_sectors(start, count, buf)
}

/// 校验块请求的 `count` 与缓冲区长度, 返回请求字节数.
fn checked_block_bytes(count: u32, buf_len: usize) -> KernelResult<usize> {
    if count == 0 || !buf_len.is_multiple_of(BLOCK_SECTOR_SIZE) {
        return Err(KernelError::InvalidArgument);
    }
    let bytes = (count as usize)
        .checked_mul(BLOCK_SECTOR_SIZE)
        .ok_or(KernelError::InvalidArgument)?;
    if buf_len < bytes {
        return Err(KernelError::InvalidArgument);
    }
    Ok(bytes)
}

/// 启动期块队列 QD 探针 (仅 `ahci-qd-probe` 诊断 feature).
///
/// 一次性向设备队列提交 `count` 个单扇区读, 由 runner 按硬件队列深度
/// 批量下发, 返回 `(提交数, 成功完成数)`. 仅用于 QEMU AHCI 腿取证;
/// 日常构建不编译.
#[cfg(feature = "ahci-qd-probe")]
#[must_use]
pub fn egdf_blk_qd_probe(drive: u8, count: u16) -> (u32, u32) {
    match lookup_block_handle_for_batch(drive) {
        Ok(block) => block.qd_probe(count),
        Err(_) => (0, 0),
    }
}

/// 通过 EGDF 检查块设备是否存在.
#[must_use]
pub fn egdf_blk_is_present(drive: u8) -> bool {
    let Ok(block) = lookup_block_handle(drive) else {
        return false;
    };
    block.is_present()
}

/// 通过 EGDF 获取块设备总扇区数.
#[must_use]
pub fn egdf_blk_total_sectors(drive: u8) -> u64 {
    match lookup_block_handle(drive) {
        Ok(block) => block.total_sectors(),
        Err(_) => 0,
    }
}

/// 获取指定块设备当前未完成请求数 (待执行 + 在飞).
///
/// 用于热插拔状态 ABI 的 `io_count`; 设备墓碑化后仍可读取在飞计数,
/// 直到 `Arc` 句柄最后一个调用方返回.
#[must_use]
pub fn egdf_blk_outstanding(drive: u8) -> u32 {
    let block = {
        let devices = EGDF_DEVICES.lock();
        let idx = drive as usize;
        if idx >= devices.len() || devices[idx].proto != EGDFProto::Block {
            return 0;
        }
        devices[idx].block.clone()
    };
    block.map_or(0, |block| block.outstanding())
}

/// 获取块设备名称
pub fn egdf_blk_name(drive: u8) -> Option<&'static str> {
    let devices = EGDF_DEVICES.lock();
    let idx = drive as usize;
    if idx >= devices.len() {
        return None;
    }
    if devices[idx].proto != EGDFProto::Block {
        return None;
    }
    Some(devices[idx].name)
}

/// 获取块设备综合信息 (name, `is_present`, `total_sectors`)
#[must_use]
pub fn egdf_blk_info(drive: u8) -> (&'static str, bool, u64) {
    let name = egdf_blk_name(drive).unwrap_or("unknown");
    let present = egdf_blk_is_present(drive);
    let sectors = egdf_blk_total_sectors(drive);
    (name, present, sectors)
}

/// 获取块设备数量
#[must_use]
pub fn egdf_blk_count() -> usize {
    egdf_count_by_proto(EGDFProto::Block)
}

/// 枚举所有块设备在 `EGDF_DEVICES` 中的索引 (含已墓碑化的设备)。
///
/// 用于向热插拔状态上报逐设备状态: `drive` 必须与 `egdf_blk_read/write`
/// 使用的索引一致, 因此按全局下标返回而非按块设备重新编号。
pub fn egdf_blk_drives() -> Vec<u8> {
    EGDF_DEVICES
        .lock()
        .iter()
        .enumerate()
        .filter(|(_, d)| d.proto == EGDFProto::Block)
        .map(|(i, _)| crate::privileged::glue::low_u8_from_usize(i))
        .collect()
}

/// 查询块设备是否已被墓碑化移除。
pub fn egdf_blk_is_removed(drive: u8) -> bool {
    let devices = EGDF_DEVICES.lock();
    let idx = drive as usize;
    if idx >= devices.len() {
        return false;
    }
    let dev = &devices[idx];
    dev.proto == EGDFProto::Block && dev.state == DeviceState::Removed
}

// ── 字符设备 I/O (统一入口) ──

/// 通过 EGDF 向第一个就绪字符设备写入字节
///
/// 遍历 `EGDF_DEVICES` 查找第一个 proto=Char+Ready 且携带 `CharOps` 的设备,
/// 通过其 write 函数指针输出数据。用于内核日志串口输出等。
pub fn egdf_char_write(data: &[u8]) {
    let devices = EGDF_DEVICES.lock();
    for dev in devices.iter() {
        if dev.proto != EGDFProto::Char {
            continue;
        }
        if dev.state != DeviceState::Ready {
            continue;
        }
        if let Some(ops) = dev.char_ops() {
            ops.write(dev.driver_data, data);
            return;
        }
    }
}

/// 通过 EGDF 从第一个就绪字符设备读取字节
pub fn egdf_char_read(buf: &mut [u8]) -> usize {
    let devices = EGDF_DEVICES.lock();
    for dev in devices.iter() {
        if dev.proto != EGDFProto::Char {
            continue;
        }
        if dev.state != DeviceState::Ready {
            continue;
        }
        if let Some(ops) = dev.char_ops() {
            return ops.read(dev.driver_data, buf);
        }
    }
    0
}

// ── 输入设备 I/O (统一入口) ──

/// 通过 EGDF 从第一个就绪输入设备读取一个字符
pub fn egdf_input_read() -> Option<u8> {
    let devices = EGDF_DEVICES.lock();
    for dev in devices.iter() {
        if dev.proto != EGDFProto::Input {
            continue;
        }
        if dev.state != DeviceState::Ready {
            continue;
        }
        if let Some(ops) = dev.input_ops() {
            return ops.read_char(dev.driver_data);
        }
    }
    None
}

/// 通过 EGDF 检查第一个就绪输入设备是否有数据
pub fn egdf_input_has_data() -> bool {
    let devices = EGDF_DEVICES.lock();
    for dev in devices.iter() {
        if dev.proto != EGDFProto::Input {
            continue;
        }
        if dev.state != DeviceState::Ready {
            continue;
        }
        if let Some(ops) = dev.input_ops() {
            return ops.has_char(dev.driver_data);
        }
    }
    false
}

// ── 工具 ──

/// 将 `Box` 转换为裸指针 (`Box::into_raw`) 并擦除类型, 所有权移交调用方.
#[must_use]
pub fn box_to_raw<T: ?Sized>(b: Box<T>) -> *mut u8 {
    Box::into_raw(b).cast::<u8>()
}

// ── Driver trait 集成 ──

struct DriverObject {
    ptr: *mut dyn Driver,
}

impl Drop for DriverObject {
    fn drop(&mut self) {
        // SAFETY: `self.ptr` 来自 `egdf_register_driver` 的 `Box::into_raw(Box<dyn Driver>)`,
        // DriverObject 持有其所有权; 本 Drop 是该指针唯一的 `Box::from_raw` 归还点.
        unsafe {
            drop(Box::from_raw(self.ptr));
        }
    }
}

/// 注册由 EGDF 持有所有权的 `Driver` 设备 (自动调用其 `init`), 返回设备 id.
pub fn egdf_register_driver(
    name: &'static str,
    proto: EGDFProto,
    io_base: Option<u64>,
    irq: Option<u8>,
    mut driver: Box<dyn Driver>,
) -> u32 {
    let state = match driver.init() {
        Ok(()) => DeviceState::Ready,
        Err(e) => {
            crate::klog_warn!(Driver, "EGDF driver '{}' init failed: {}", name, e);
            DeviceState::Failed
        }
    };
    let raw = Box::into_raw(driver);
    let obj = Box::new(DriverObject { ptr: raw });
    let obj_ptr = Box::into_raw(obj).cast::<u8>();
    let id = NEXT_DEVICE_ID.fetch_add(1, Ordering::Relaxed);
    let dev = EGDFDevice {
        id,
        name,
        proto,
        state,
        io_base,
        irq,
        driver_data: obj_ptr,
        driver_owned: true,
        ops: None,
        block: None,
    };
    {
        let mut devices = EGDF_DEVICES.lock();
        devices.push(dev);
    }
    notify_last_registered();
    attach_devtree_node(name, proto, id, io_base, irq, state);
    id
}

/// 注册带 Driver trait 和 I/O 操作表的设备
pub fn egdf_register_driver_with_ops(
    name: &'static str,
    proto: EGDFProto,
    io_base: Option<u64>,
    irq: Option<u8>,
    mut driver: Box<dyn Driver>,
    ops: EGDFOps,
) -> u32 {
    let state = match driver.init() {
        Ok(()) => DeviceState::Ready,
        Err(e) => {
            crate::klog_warn!(Driver, "EGDF driver '{}' init failed: {}", name, e);
            DeviceState::Failed
        }
    };
    let raw = Box::into_raw(driver);
    let obj = Box::new(DriverObject { ptr: raw });
    let obj_ptr = Box::into_raw(obj).cast::<u8>();
    let id = NEXT_DEVICE_ID.fetch_add(1, Ordering::Relaxed);
    let dev = EGDFDevice {
        id,
        name,
        proto,
        state,
        io_base,
        irq,
        driver_data: obj_ptr,
        driver_owned: true,
        ops: Some(ops),
        block: None,
    };
    {
        let mut devices = EGDF_DEVICES.lock();
        devices.push(dev);
    }
    notify_last_registered();
    attach_devtree_node(name, proto, id, io_base, irq, state);
    id
}

fn driver_from_obj<'a>(ptr: *mut u8) -> &'a mut dyn Driver {
    // SAFETY: ptr 来自 `EGDF_DEVICES` 中 `driver_owned=true` 条目的 `driver_data`,
    // 由 egdf_register_driver 以 `Box::into_raw(Box<DriverObject>)` 生成; 本处把它重建为
    // &mut DriverObject (独占借用, 非只读), 且调用发生在 EGDF_DEVICES 锁内, 无第二个借用.
    let obj: &mut DriverObject = unsafe { &mut *(ptr as usize as *mut DriverObject) };
    // SAFETY: obj.ptr 指向 `Box<dyn Driver>` 的 trait object, 由 DriverObject 持有所有权;
    // 返回 &mut dyn Driver 供 init/shutdown 独占调用, 生命周期绑定 &mut DriverObject.
    unsafe { &mut *obj.ptr }
}

/// 初始化所有未初始化且由 EGDF 自持的驱动设备, 并注册进程退出清理回调.
pub fn egdf_init_all() {
    // DP-3b: 注册 EGDF IRQ softirq 投递处理器。必须在任何用户态驱动 bind
    // 之前完成；即使提前到达的中断只会留下 pending 位，也不会误投递。
    crate::privileged::egdf::user_driver::egdf_irq_init();

    // 注册进程退出清理回调, 解耦 proc→egdf 依赖
    // SAFETY: egdf_process_cleanup 是 'static 函数指针, 在内核运行期间始终有效.
    unsafe {
        crate::privileged::process_cleanup::register_process_cleanup(
            crate::privileged::egdf::user_driver::egdf_process_cleanup,
        );
    }

    let mut devices = EGDF_DEVICES.lock();
    for dev in devices.iter_mut() {
        if dev.state == DeviceState::Uninit && dev.driver_owned && !dev.driver_data.is_null() {
            let name = dev.name;
            let driver = driver_from_obj(dev.driver_data);
            match driver.init() {
                Ok(()) => dev.state = DeviceState::Ready,
                Err(e) => {
                    crate::klog_warn!(Driver, "EGDF driver '{}' init failed: {}", name, e);
                    dev.state = DeviceState::Failed;
                }
            }
        }
    }
}

/// 关闭所有就绪且由 EGDF 自持的驱动设备 (调用 `shutdown` 并释放驱动对象).
pub fn egdf_shutdown_all() {
    let mut devices = EGDF_DEVICES.lock();
    for dev in devices.iter_mut() {
        if dev.state == DeviceState::Ready && dev.driver_owned && !dev.driver_data.is_null() {
            {
                let driver = driver_from_obj(dev.driver_data);
                let _ = driver.shutdown();
            }
            dev.state = DeviceState::Failed;
            // SAFETY: `dev.driver_owned` 为真, 保证 `driver_data` 由
            // `egdf_register_driver*` 经 `Box::into_raw(DriverObject)` 写入,
            // 类型一致且归 EGDF 所有; 非空已由上方条件校验。
            unsafe {
                drop(Box::from_raw(dev.driver_data as usize as *mut DriverObject));
            }
            dev.driver_data = core::ptr::null_mut();
        }
    }
}

// ── 单元测试 ──

#[cfg(test)]
mod tests {
    use super::super::driver::DriverError;
    use super::*;

    /// 注册表类用例的互斥锁.
    ///
    /// 用例共享全局 `EGDF_DEVICES`, 且普遍以 `clear()` 开场并按返回的下标
    /// (`idx`) 回查设备; 并行 test runner 下清表/注册会互相错位下标, 造成偶发
    /// 失败 (2026-09-24 UT-06, 口径同 privileged/timer/tick.rs 的 FREQ_TEST_LOCK).
    static EGDF_TEST_LOCK: crate::privileged::sync::IrqSpinLock<()> =
        crate::privileged::sync::IrqSpinLock::new(());

    struct TestDriver {
        name: &'static str,
        /// init() 被调用的观测标志.
        ///
        /// 不能再用 `driver_as_ref::<TestDriver>()` 读自身字段: `driver_data`
        /// 现存的是一次 `Box<DriverObject>` 包装 (见 `egdf_register_driver`),
        /// 按具体驱动类型解引用是类型混淆 (2026-09-24 UT-06 实测修正).
        init_called: &'static core::sync::atomic::AtomicBool,
    }

    impl Driver for TestDriver {
        fn name(&self) -> &'static str {
            self.name
        }
        fn device_type(&self) -> super::super::driver::DeviceType {
            super::super::driver::DeviceType::Other
        }

        fn init(&mut self) -> core::result::Result<(), DriverError> {
            self.init_called
                .store(true, core::sync::atomic::Ordering::Relaxed);
            Ok(())
        }

        fn shutdown(&mut self) -> core::result::Result<(), DriverError> {
            Ok(())
        }
    }

    #[test]
    fn test_proto_as_str() {
        assert_eq!(EGDFProto::Block.as_str(), "block");
        assert_eq!(EGDFProto::Net.as_str(), "net");
    }

    #[test]
    fn test_device_state() {
        assert_eq!(DeviceState::Uninit as u8, DeviceState::Uninit as u8);
        assert_ne!(DeviceState::Ready as u8, DeviceState::Failed as u8);
    }

    #[test]
    fn test_register_and_find() {
        let _lock = EGDF_TEST_LOCK.lock();
        let dummy: Box<u32> = Box::new(42u32);
        let raw = box_to_raw(dummy);

        let id = egdf_register("test_dev", EGDFProto::Other, None, None, raw);
        assert!(id > 0);

        assert!(egdf_find_by_name("test_dev").is_some());
        assert_eq!(egdf_count(), 1);

        EGDF_DEVICES.lock().clear();
        // SAFETY: `raw` 由上方 `box_to_raw(Box::new(42u32))` 产生, 本用例是唯一所有者;
        // 清表后按原类型 u32 归还 Box.
        unsafe {
            drop(Box::from_raw(raw as *mut u32));
        }
    }

    #[test]
    fn test_register_driver_auto_init() {
        let _lock = EGDF_TEST_LOCK.lock();
        static AUTO_INIT_CALLED: core::sync::atomic::AtomicBool =
            core::sync::atomic::AtomicBool::new(false);

        let driver = Box::new(TestDriver {
            name: "test",
            init_called: &AUTO_INIT_CALLED,
        });
        let id = egdf_register_driver("test_drv", EGDFProto::Other, None, None, driver);
        assert!(id > 0);

        egdf_with_device(id, |dev| {
            assert_eq!(dev.state, DeviceState::Ready);
        });
        // 注册即自动 init (见 egdf_register_driver 内的 driver.init() 调用)
        assert!(AUTO_INIT_CALLED.load(core::sync::atomic::Ordering::Relaxed));

        let ptr = egdf_unregister(id).unwrap();
        // SAFETY: `egdf_register_driver` 存入的是 Box<DriverObject> 包装,
        // 其 Drop 负责释放内部 Box<dyn Driver> (详见实现).
        unsafe {
            drop(Box::from_raw(ptr as *mut DriverObject));
        }
    }

    #[test]
    fn test_rust_ffi() {
        assert!(alloc::format!("{:?}", EGDFProto::Char).contains("Char"));
        assert_eq!(EGDFProto::Input.as_str(), "input");
    }

    #[test]
    fn test_blk_read_invalid_drive() {
        let mut buf = [0u8; 512];
        // 越界 drive 返回 -EIO (KernelError::Io), 非裸 -1;
        // 与 test_t4_1_drive_oob_via_trait 的既有断言口径一致 (UT-06 实测修正).
        assert_eq!(egdf_blk_read(255, 0, &mut buf), -5);
    }

    // NetOps 字段类型是 `extern "C" fn` 指针, 闭包不能强转为 C fn, 故用具名函数.
    extern "C" fn mock_net_send(_: *mut u8, _: *const u8, _: u32) -> i32 {
        0
    }
    extern "C" fn mock_net_try_receive(_: *mut u8, _: *mut u8, _: u32) -> i32 {
        0
    }
    extern "C" fn mock_net_get_mac(_: *mut u8, _: *mut [u8; 6]) {}
    extern "C" fn mock_net_handle_irq(_: *mut u8) {}

    #[test]
    fn test_register_with_ops() {
        let _lock = EGDF_TEST_LOCK.lock();
        let dummy: Box<u8> = Box::new(0u8);
        let raw = box_to_raw(dummy);
        let id = egdf_register_with_ops(
            "mock_net",
            EGDFProto::Net,
            None,
            None,
            raw,
            // 使用 Net 变体替代已移除的 Block 变体
            EGDFOps::Net(&crate::privileged::egdf::proto_net::NetOps {
                send: mock_net_send,
                try_receive: mock_net_try_receive,
                get_mac: mock_net_get_mac,
                handle_irq: Some(mock_net_handle_irq),
            }),
        );
        assert!(id > 0);
        let mut devices = EGDF_DEVICES.lock();
        assert!(devices.iter().any(|d| d.id == id && d.ops.is_some()));
        // 复用同一 guard 内 clear: EGDF_DEVICES 为非重入 Mutex,
        // 原写法「guard 存活期间再次 lock()」为自死锁 (guard 的 drop 作用域至函数末尾).
        devices.clear();
        // SAFETY: `raw` 由本用例 `box_to_raw(Box::new(0u8))` 产生且是唯一所有者;
        // 清表后按原类型 u8 归还 Box.
        unsafe {
            drop(Box::from_raw(raw as *mut u8));
        }
    }

    // ==========================================================================
    // BlockDevice trait 注册路径测试
    // ==========================================================================
    //
    // 验证: register_block_device + egdf_register_block_dev 走 trait dispatch
    // 这些测试用 MockBlockDevice (本地 struct) 验证
    // BlockDevice trait 直接被 egdf_blk_read/write 调用.

    struct MockBlockDevice {
        counter: u64,
        last_sector: u64,
        last_written: [u8; 16],
    }

    impl MockBlockDevice {
        const fn new() -> Self {
            Self {
                counter: 0,
                last_sector: 0,
                last_written: [0u8; 16],
            }
        }
    }

    impl BlockDevice for MockBlockDevice {
        fn blk_read(&mut self, sector: u64, buf: &mut [u8]) -> i32 {
            self.counter += 1;
            self.last_sector = sector;
            if buf.len() < 512 {
                return -1;
            }
            // 写一个 magic 模式, 测试用
            for i in 0..16 {
                buf[i] = b'T'; // 标识 "通过 trait 来的数据"
            }
            buf[16] = (sector & 0xFF) as u8;
            0
        }
        fn blk_write(&mut self, sector: u64, buf: &[u8]) -> i32 {
            self.counter += 1;
            self.last_sector = sector;
            for i in 0..16.min(buf.len()) {
                self.last_written[i] = buf[i];
            }
            0
        }
        fn blk_is_present(&self) -> bool {
            true
        }
        fn blk_total_sectors(&self) -> u64 {
            2048
        }
    }

    /// 记录 EGDF 分块调用的批量块设备桩.
    struct ChunkMockBlockDevice {
        max_sectors: u16,
        calls: usize,
        starts: [u64; 32],
        counts: [u16; 32],
        write_calls: usize,
    }

    impl ChunkMockBlockDevice {
        const fn new(max_sectors: u16) -> Self {
            Self {
                max_sectors,
                calls: 0,
                starts: [0; 32],
                counts: [0; 32],
                write_calls: 0,
            }
        }

        fn record(&mut self, sector: u64, buf: &[u8]) -> i32 {
            if buf.len() % 512 != 0 || self.calls >= self.starts.len() {
                return -1;
            }
            self.starts[self.calls] = sector;
            self.counts[self.calls] = crate::privileged::glue::low_u16_from_usize(buf.len() / 512);
            self.calls += 1;
            0
        }
    }

    impl BlockDevice for ChunkMockBlockDevice {
        fn blk_read(&mut self, _sector: u64, _buf: &mut [u8]) -> i32 {
            0
        }

        fn blk_write(&mut self, _sector: u64, _buf: &[u8]) -> i32 {
            self.write_calls += 1;
            0
        }

        fn blk_max_sectors(&self) -> u16 {
            self.max_sectors
        }

        fn blk_read_multi(&mut self, sector: u64, buf: &mut [u8]) -> i32 {
            self.record(sector, buf)
        }

        fn blk_write_multi(&mut self, sector: u64, buf: &[u8]) -> i32 {
            let rc = self.record(sector, buf);
            if rc == 0 {
                self.write_calls += 1;
            }
            rc
        }

        fn blk_is_present(&self) -> bool {
            true
        }

        fn blk_total_sectors(&self) -> u64 {
            4096
        }
    }

    /// 1. 注册路径: register_block_device + egdf_register_block_dev
    #[test]
    fn test_t4_1_register_via_trait() {
        let _lock = EGDF_TEST_LOCK.lock();
        EGDF_DEVICES.lock().clear();
        let mock: &'static mut MockBlockDevice = Box::leak(Box::new(MockBlockDevice::new()));
        let idx = egdf_register_block_dev("trait_blk", None, None, mock);
        assert_eq!(egdf_count_by_proto(EGDFProto::Block), 1);
        let mut devices = EGDF_DEVICES.lock();
        {
            let dev = &devices[idx as usize];
            assert!(dev.block.is_some(), "block 句柄应被设置");
            assert!(dev.ops.is_none(), "Block 字段应为空 (block 句柄已替代)");
        }
        // 复用同一 guard 内 clear: EGDF_DEVICES 为非重入 Mutex,
        // 原写法「guard 存活期间再次 lock()」为自死锁.
        devices.clear();
    }

    /// trait dispatch: egdf_blk_read 调 MockBlockDevice.blk_read
    #[test]
    fn test_t4_1_egdf_blk_read_via_trait() {
        let _lock = EGDF_TEST_LOCK.lock();
        EGDF_DEVICES.lock().clear();
        // 以裸指针持有泄漏对象: 注册表取走 `&'static mut` 后仍需读回 mock 的观测字段.
        let mock_ptr: *mut MockBlockDevice = Box::leak(Box::new(MockBlockDevice::new()));
        // SAFETY: mock_ptr 由 Box::leak 产生, 在测试进程生命周期内始终有效且独占.
        let idx = egdf_register_block_dev("trait_blk_read", None, None, unsafe { &mut *mock_ptr });

        let mut buf = [0u8; 512];
        let r = egdf_blk_read(idx as u8, 7, &mut buf);
        assert_eq!(r, 0, "egdf_blk_read 应成功");
        assert_eq!(buf[0], b'T', "数据应来自 MockBlockDevice (trait)");
        assert_eq!(buf[16], 7, "sector 7 应被传到 trait");
        // SAFETY: 同上述; 注册表只持有该对象的可变引用, 此处无并发访问.
        let (counter, last_sector) = unsafe { ((*mock_ptr).counter, (*mock_ptr).last_sector) };
        assert_eq!(counter, 1, "MockBlockDevice.blk_read 应被调用 1 次");
        assert_eq!(last_sector, 7);

        EGDF_DEVICES.lock().clear();
    }

    /// 3. trait dispatch: egdf_blk_write 调 MockBlockDevice.blk_write
    #[test]
    fn test_t4_1_egdf_blk_write_via_trait() {
        let _lock = EGDF_TEST_LOCK.lock();
        EGDF_DEVICES.lock().clear();
        // 理由同 test_t4_1_egdf_blk_read_via_trait.
        let mock_ptr: *mut MockBlockDevice = Box::leak(Box::new(MockBlockDevice::new()));
        // SAFETY: mock_ptr 由 Box::leak 产生, 在测试进程生命周期内始终有效且独占.
        let idx = egdf_register_block_dev("trait_blk_write", None, None, unsafe { &mut *mock_ptr });

        let buf = [b'X'; 512];
        let r = egdf_blk_write(idx as u8, 99, &buf);
        assert_eq!(r, 0, "egdf_blk_write 应成功");
        // SAFETY: 同上述; 注册表只持有该对象的可变引用, 此处无并发访问.
        let (last_sector, first_written) =
            unsafe { ((*mock_ptr).last_sector, (*mock_ptr).last_written[0]) };
        assert_eq!(last_sector, 99);
        assert_eq!(first_written, b'X', "数据应传到 MockBlockDevice");

        EGDF_DEVICES.lock().clear();
    }

    /// 4. trait 分发: egdf_blk_is_present / total_sectors
    #[test]
    fn test_t4_1_egdf_blk_metadata_via_trait() {
        let _lock = EGDF_TEST_LOCK.lock();
        EGDF_DEVICES.lock().clear();
        let mock: &'static mut MockBlockDevice = Box::leak(Box::new(MockBlockDevice::new()));
        let idx = egdf_register_block_dev("trait_blk_meta", None, None, mock);

        assert!(egdf_blk_is_present(idx as u8));
        assert_eq!(egdf_blk_total_sectors(idx as u8), 2048);

        EGDF_DEVICES.lock().clear();
    }

    /// 优先级: block_dev 路径
    #[test]
    fn test_t4_1_block_dev_takes_priority() {
        let _lock = EGDF_TEST_LOCK.lock();
        EGDF_DEVICES.lock().clear();
        let mock: &'static mut MockBlockDevice = Box::leak(Box::new(MockBlockDevice::new()));
        let idx = egdf_register_block_dev("priority_blk", None, None, mock);

        let mut buf = [0u8; 512];
        egdf_blk_read(idx as u8, 1, &mut buf);
        assert_eq!(buf[0], b'T', "block_dev 路径应返回 'T'");
        EGDF_DEVICES.lock().clear();
    }

    /// 7. 边界: buf.len() < 512 应返回 -EINVAL (无论 block_dev 路径)
    #[test]
    fn test_t4_1_buf_too_small_via_trait() {
        let _lock = EGDF_TEST_LOCK.lock();
        EGDF_DEVICES.lock().clear();
        // 理由同 test_t4_1_egdf_blk_read_via_trait.
        let mock_ptr: *mut MockBlockDevice = Box::leak(Box::new(MockBlockDevice::new()));
        // SAFETY: mock_ptr 由 Box::leak 产生, 在测试进程生命周期内始终有效且独占.
        let idx = egdf_register_block_dev("small_buf_blk", None, None, unsafe { &mut *mock_ptr });

        let mut small = [0u8; 256];
        let r = egdf_blk_read(idx as u8, 0, &mut small);
        assert_eq!(r, -22); // -EINVAL
        // SAFETY: 同上述; 注册表只持有该对象的可变引用, 此处无并发访问.
        let counter = unsafe { (*mock_ptr).counter };
        assert_eq!(counter, 0, "Mock 不应被调用 (校验前置)");

        EGDF_DEVICES.lock().clear();
    }

    /// 8. 批量入口按驱动上限分块.
    #[test]
    fn test_t4_1_multi_sector_chunks_by_driver_limit() {
        let _lock = EGDF_TEST_LOCK.lock();
        EGDF_DEVICES.lock().clear();
        let mock_ptr: *mut ChunkMockBlockDevice = Box::leak(Box::new(ChunkMockBlockDevice::new(4)));
        // SAFETY: mock_ptr 由 Box::leak 产生, 在测试进程生命周期内始终有效且独占.
        let idx = egdf_register_block_dev("chunk_blk", None, None, unsafe { &mut *mock_ptr });

        let mut buf = alloc::vec![0u8; 10 * 512];
        assert_eq!(egdf_blk_read_sectors(idx as u8, 100, 10, &mut buf), Ok(()));
        // SAFETY: 同上述; 注册表只持有该对象的可变引用, 此处无并发访问.
        let mock = unsafe { &mut *mock_ptr };
        assert_eq!(mock.calls, 3, "10 扇区 / 上限 4 应分成 3 块");
        assert_eq!(mock.starts[..3], [100, 104, 108]);
        assert_eq!(mock.counts[..3], [4, 4, 2]);

        assert_eq!(egdf_blk_write_sectors(idx as u8, 200, 10, &buf), Ok(()));
        assert_eq!(mock.calls, 6);
        assert_eq!(mock.starts[3..6], [200, 204, 208]);
        assert_eq!(mock.counts[3..6], [4, 4, 2]);
        assert_eq!(mock.write_calls, 3);

        EGDF_DEVICES.lock().clear();
    }

    /// 9. 1 MiB 顺序读写按 128 扇区上限分块, 命令数从 2048 降到 16.
    #[test]
    fn test_t4_1_one_mib_uses_batch_chunks() {
        let _lock = EGDF_TEST_LOCK.lock();
        EGDF_DEVICES.lock().clear();
        let mock_ptr: *mut ChunkMockBlockDevice =
            Box::leak(Box::new(ChunkMockBlockDevice::new(128)));
        // SAFETY: mock_ptr 由 Box::leak 产生, 在测试进程生命周期内始终有效且独占.
        let idx = egdf_register_block_dev("mib_blk", None, None, unsafe { &mut *mock_ptr });

        let mut buf = alloc::vec![0u8; 1024 * 1024];
        assert_eq!(egdf_blk_read_sectors(idx as u8, 0, 2048, &mut buf), Ok(()));
        // SAFETY: 同上述; 注册表只持有该对象的可变引用, 此处无并发访问.
        let mock = unsafe { &mut *mock_ptr };
        assert_eq!(mock.calls, 16, "1 MiB / 128 扇区 = 16 次批量命令");
        assert!(mock.counts[..16].iter().all(|&count| count == 128));

        assert_eq!(egdf_blk_write_sectors(idx as u8, 4096, 2048, &buf), Ok(()));
        assert_eq!(mock.calls, 32);
        assert!(mock.counts[16..32].iter().all(|&count| count == 128));

        EGDF_DEVICES.lock().clear();
    }

    /// 10. 批量入口的零长度/非 512 倍数/零扇区错误, 单扇区入口只接受恰好 512 字节.
    #[test]
    fn test_t4_1_multi_sector_rejects_invalid_length() {
        let _lock = EGDF_TEST_LOCK.lock();
        EGDF_DEVICES.lock().clear();
        let mock_ptr: *mut ChunkMockBlockDevice = Box::leak(Box::new(ChunkMockBlockDevice::new(4)));
        // SAFETY: mock_ptr 由 Box::leak 产生, 在测试进程生命周期内始终有效且独占.
        let idx = egdf_register_block_dev("bad_len_blk", None, None, unsafe { &mut *mock_ptr });

        let mut odd = alloc::vec![0u8; 513];
        let mut wide = alloc::vec![0u8; 1024];
        assert_eq!(
            egdf_blk_read_sectors(idx as u8, 0, 1, &mut odd),
            Err(KernelError::InvalidArgument)
        );
        assert_eq!(
            egdf_blk_write_sectors(idx as u8, 0, 1, &odd),
            Err(KernelError::InvalidArgument)
        );
        assert_eq!(
            egdf_blk_read_sectors(idx as u8, 0, 0, &mut []),
            Err(KernelError::InvalidArgument)
        );
        // 单扇区入口拒绝非 512 与超过 512 的缓冲区.
        assert_eq!(egdf_blk_read(idx as u8, 0, &mut odd), -22);
        assert_eq!(egdf_blk_write(idx as u8, 0, &odd), -22);
        assert_eq!(egdf_blk_read(idx as u8, 0, &mut wide), -22);
        assert_eq!(egdf_blk_write(idx as u8, 0, &wide), -22);

        // SAFETY: 同上述; 注册表只持有该对象的可变引用, 此处无并发访问.
        let mock = unsafe { &mut *mock_ptr };
        assert_eq!(mock.calls, 0, "校验失败不得进入驱动");

        EGDF_DEVICES.lock().clear();
    }

    /// 8. 边界: drive OOB 应返回 -EIO (无 panic)
    #[test]
    fn test_t4_1_drive_oob_via_trait() {
        let _lock = EGDF_TEST_LOCK.lock();
        EGDF_DEVICES.lock().clear();
        let mut buf = [0u8; 512];
        assert_eq!(egdf_blk_read(255, 0, &mut buf), -5); // -EIO
        assert_eq!(egdf_blk_write(255, 0, &buf), -5);
        assert!(!egdf_blk_is_present(255));
        assert_eq!(egdf_blk_total_sectors(255), 0);
    }
}
