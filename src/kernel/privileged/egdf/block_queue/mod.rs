//! EGDF 块设备请求队列、调度策略与驱动句柄 (B-02/B-03).
//!
//! 本模块只做三件事:
//! - 每设备一个 `BlockQueue`: 保存待执行请求, 选出一个 runner 串行执行;
//! - `BlockCompletion`: 同步调用者的完成等待, 用完成标记 + 调度器阻塞/唤醒;
//! - [`BlockHandle`]: 把 "队列 + 驱动互斥 + 能力快照" 绑成一个稳定句柄,
//!   供 EGDF 在释放 `EGDF_DEVICES` 锁后使用.
//!
//! 调度策略在注册时按设备能力固定: SSD/NVMe/未知非旋转介质用 `none`
//! (FIFO), 机械盘用 `deadline` (读/写 LBA 树 + 截止期 FIFO + C-LOOK
//! 批内方向 + 写饥饿守卫 + Flush 屏障). 策略只重排等待队列, 不抢占
//! 已下发给驱动的请求; 单 runner 仍是唯一的执行者.

use alloc::collections::{BTreeMap, VecDeque};
use alloc::sync::Arc;
#[cfg(feature = "ahci-qd-probe")]
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};

use super::{BLOCK_SECTOR_SIZE, BlockBatchOp, BlockBatchRequest, BlockDevice};
use crate::privileged::error::{KernelError, KernelResult};
use crate::privileged::proc::{
    BlockReason, process_get_current_pid, scheduler_block, scheduler_unblock, scheduler_yield_ex,
};
use crate::privileged::sync::{IrqSpinLock, Mutex, in_irq_context};
use crate::privileged::timer::get_time_ms;

/// 每设备队列的最大未完成请求数 (含在飞请求).
pub(crate) const BLOCK_QUEUE_DEPTH: usize = 256;

/// 一次批量派发的最大请求数 (B-04; AHCI NCQ 上限 32).
const BLOCK_BATCH_MAX: usize = 32;

/// 读请求的默认截止期 (毫秒).
const DEADLINE_READ_MS: u64 = 500;
/// 写请求的默认截止期 (毫秒).
const DEADLINE_WRITE_MS: u64 = 5_000;
/// 连续放行多少个读后强制放行一个写 (写饥饿守卫).
const DEADLINE_READ_BATCH: usize = 16;

/// 块请求操作类型.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum BlockOp {
    /// 读.
    Read,
    /// 写.
    Write,
    /// 持久化屏障: 等待此前所有写完成后下发设备 flush.
    Flush,
}

mod deadline;
mod handle;
mod queue;

pub use handle::BlockHandle;

/// 块设备调度策略 (注册时固定, 不做运行时切换).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum BlockPolicy {
    /// 提交顺序, 不重排.
    None,
    /// 机械盘 deadline 精简版.
    Deadline,
}

/// 完成对象: runner 与同步调用者之间唯一的交接面.
///
/// `done/result` 用 Release/Acquire 配对; `pid` 只用于唤醒, 允许在
/// 完成之后才写入 (等待者阻塞后复核 done 并自行撤销阻塞, 与
/// `wait4` 的丢唤醒闭窗模式同构).
pub(crate) struct BlockCompletion {
    done: AtomicBool,
    result: AtomicI32,
    pid: AtomicU32,
}

impl BlockCompletion {
    const fn new() -> Self {
        Self {
            done: AtomicBool::new(false),
            result: AtomicI32::new(0),
            pid: AtomicU32::new(0),
        }
    }

    /// 发布完成结果, 返回需要唤醒的 pid (0 表示无需唤醒).
    fn complete(&self, result: i32) -> Option<u32> {
        self.result.store(result, Ordering::Release);
        self.done.store(true, Ordering::Release);
        let pid = self.pid.load(Ordering::Acquire);
        if pid == 0 { None } else { Some(pid) }
    }

    /// 已完成时返回结果; 未完成返回 `None`.
    fn try_result(&self) -> Option<i32> {
        if self.done.load(Ordering::Acquire) {
            Some(self.result.load(Ordering::Acquire))
        } else {
            None
        }
    }

    /// 等待完成并返回驱动结果.
    ///
    /// 进程上下文走 "登记 pid → `scheduler_block` → 复核 → 必要时
    /// `scheduler_unblock` 撤销阻塞" 的丢唤醒闭窗路径; 无进程上下文
    /// (pid 0) 只允许忙等, 调用方在 `submit` 时已保证这种上下文只能
    /// 成为 runner, 不会真正走到长等待.
    fn wait(&self) -> i32 {
        if let Some(result) = self.try_result() {
            return result;
        }

        let pid = process_get_current_pid();
        if pid == 0 || in_irq_context() {
            while !self.done.load(Ordering::Acquire) {
                core::hint::spin_loop();
            }
            return self.result.load(Ordering::Acquire);
        }

        loop {
            if let Some(result) = self.try_result() {
                return result;
            }
            // 先登记 pid, 再置 Blocked; runner 若在两步之间完成, 会看到
            // 本 pid 并尝试唤醒. 若唤醒落在置 Blocked 之前, 下面的复核
            // 会看到 done 并调用 scheduler_unblock 撤销阻塞.
            self.pid.store(pid, Ordering::Release);
            crate::klog_warn!(Driver, "[BLKQ-DBG] completion wait sleep pid={}", pid);
            scheduler_block(BlockReason::WaitingForIo);
            if let Some(result) = self.try_result() {
                scheduler_unblock(pid);
                return result;
            }
            scheduler_yield_ex();
        }
    }
}

/// 队列中的单个请求.
///
/// `buf_addr` 是调用方缓冲区地址, 仅在同步调用返回前有效; 调用方在
/// `BlockCompletion::wait` 返回前不会离开栈帧, 故 runner 执行该请求时
/// 缓冲区必然存活. 异步 API 不得复用本结构.
pub(crate) struct BlockRequest {
    /// 请求 id, 队列内自增.
    pub(crate) id: u64,
    /// 操作类型.
    pub(crate) op: BlockOp,
    /// 起始 LBA.
    pub(crate) lba: u64,
    /// 扇区数 (>= 1).
    pub(crate) sectors: u32,
    /// 缓冲区地址 (读为可写, 写为只读).
    pub(crate) buf_addr: usize,
    /// 缓冲区字节数, 必须是 512 的整数倍.
    pub(crate) buf_len: usize,
    /// 截止期 (毫秒); `Flush` 也记录, 但正常路径由屏障规则优先处理.
    pub(crate) deadline_ms: u64,
    /// 完成对象.
    pub(crate) completion: Arc<BlockCompletion>,
}

#[cfg(test)]
mod tests;
