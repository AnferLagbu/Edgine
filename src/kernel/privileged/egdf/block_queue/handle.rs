//! 模块 `handle`。

use super::BlockPolicy;
#[cfg(test)]
use super::deadline::PendingQueue;
use super::queue::BlockQueue;
use super::{
    AtomicU32, BLOCK_BATCH_MAX, BLOCK_SECTOR_SIZE, BlockBatchOp, BlockBatchRequest, BlockDevice,
    BlockOp, KernelError, KernelResult, Mutex, Ordering, in_irq_context,
};
#[cfg(feature = "ahci-qd-probe")]
use alloc::vec::Vec;

/// 单盘驱动互斥槽: `BLOCK_DRIVER.block_driver` 只包住一次驱动调用.
pub(super) struct BlockDriver {
    pub(super) block_driver: Mutex<Option<&'static mut dyn BlockDevice>>,
}

impl BlockDriver {
    pub(super) fn new(dev: &'static mut dyn BlockDevice) -> Self {
        Self {
            block_driver: Mutex::named("BLOCK_DRIVER.block_driver", Some(dev)),
        }
    }
}

/// 复合设备串行门: 复合设备不建立队列, 用 `COMPOSITE_DRIVER.composite_dev`
/// 把父请求串行化. 持本锁只会向下进入子盘的 `BLOCK_QUEUE` /
/// `BLOCK_DRIVER`, 不会反向取父锁.
pub(super) struct CompositeDriver {
    pub(super) composite_dev: Mutex<Option<&'static mut dyn BlockDevice>>,
}

impl CompositeDriver {
    pub(super) fn new(dev: &'static mut dyn BlockDevice) -> Self {
        Self {
            composite_dev: Mutex::named("COMPOSITE_DRIVER.composite_dev", Some(dev)),
        }
    }
}

/// 驱动访问方式: 单盘走队列 + 驱动锁, 复合设备直接串行门.
pub(super) enum DriverSlot {
    Normal(BlockDriver),
    Composite(CompositeDriver),
}

impl DriverSlot {
    pub(super) fn with_mut<R>(&self, f: impl FnOnce(&mut dyn BlockDevice) -> R) -> Option<R> {
        match self {
            Self::Normal(driver) => {
                let mut guard = driver.block_driver.lock();
                guard.as_mut().map(|dev| f(&mut **dev))
            }
            Self::Composite(driver) => {
                let mut guard = driver.composite_dev.lock();
                guard.as_mut().map(|dev| f(&mut **dev))
            }
        }
    }

    pub(super) fn with_ref<R>(&self, f: impl FnOnce(&dyn BlockDevice) -> R) -> Option<R> {
        match self {
            Self::Normal(driver) => {
                let guard = driver.block_driver.lock();
                guard.as_ref().map(|dev| f(&**dev))
            }
            Self::Composite(driver) => {
                let guard = driver.composite_dev.lock();
                guard.as_ref().map(|dev| f(&**dev))
            }
        }
    }
}

/// EGDF 块设备稳定句柄: 注册时创建, 设备移除后由 `Arc` 保活到在途调用结束.
pub struct BlockHandle {
    pub(super) driver: DriverSlot,
    pub(super) queue: Option<BlockQueue>,
    pub(super) total_sectors: u64,
    pub(super) max_sectors: u16,
    /// 注册时固定的硬件在飞请求上限 (B-04; 非批量设备为 1).
    pub(super) queue_depth: u16,
    pub(super) active: AtomicU32,
}

impl BlockHandle {
    /// 从注册入口的 `&'static mut` 建立句柄.
    ///
    /// 复合设备 (`blk_is_composite() == true`) 不建立自己的请求队列:
    /// 其 `blk_read/blk_write` 仍在 EGDF 入口直接调用, 向下拆分后由
    /// 子盘各自入队. 单盘建立队列; 旋转介质默认 `deadline`, 其余 `none`.
    pub(crate) fn new(dev: &'static mut dyn BlockDevice) -> Self {
        let composite = dev.blk_is_composite();
        let rotational = dev.blk_is_rotational();
        let max_sectors = dev.blk_max_sectors().max(1);
        let total_sectors = dev.blk_total_sectors();
        let queue_depth = dev
            .blk_queue_depth()
            .clamp(1, u16::try_from(BLOCK_BATCH_MAX).unwrap_or(u16::MAX));
        let driver = if composite {
            DriverSlot::Composite(CompositeDriver::new(dev))
        } else {
            DriverSlot::Normal(BlockDriver::new(dev))
        };
        let queue = if composite {
            None
        } else {
            let policy = if rotational {
                BlockPolicy::Deadline
            } else {
                BlockPolicy::None
            };
            Some(BlockQueue::new_with_policy(policy))
        };
        Self {
            driver,
            queue,
            total_sectors,
            max_sectors,
            queue_depth,
            active: AtomicU32::new(0),
        }
    }

    /// 设备持久化屏障; 队列语义保证此前写先完成、后续写不越过 Flush.
    pub(crate) fn flush(&self) -> i32 {
        match self.run(BlockOp::Flush, 0, 0, 0, 0) {
            Ok(result) => result,
            Err(error) => error.as_i32(),
        }
    }

    /// 单扇区读; 返回 0 或负 errno.
    pub(crate) fn read(&self, sector: u64, buf: &mut [u8]) -> i32 {
        match self.run(
            BlockOp::Read,
            sector,
            1,
            buf.as_mut_ptr() as usize,
            buf.len(),
        ) {
            Ok(result) => result,
            Err(error) => error.as_i32(),
        }
    }

    /// 单扇区写; 返回 0 或负 errno.
    pub(crate) fn write(&self, sector: u64, buf: &[u8]) -> i32 {
        match self.run(BlockOp::Write, sector, 1, buf.as_ptr() as usize, buf.len()) {
            Ok(result) => result,
            Err(error) => error.as_i32(),
        }
    }

    /// 连续读多个扇区; 按驱动 `blk_max_sectors` 分块.
    pub(crate) fn read_sectors(&self, start: u64, count: u32, buf: &mut [u8]) -> KernelResult<()> {
        let bytes = super::super::checked_block_bytes(count, buf.len())?;
        if start.checked_add(u64::from(count)).is_none() {
            return Err(KernelError::InvalidArgument);
        }
        let max_sectors = u32::from(self.max_sectors);
        let mut done = 0u32;
        while done < count {
            let chunk = (count - done).min(max_sectors);
            let offset = done as usize * BLOCK_SECTOR_SIZE;
            let end = offset + chunk as usize * BLOCK_SECTOR_SIZE;
            let chunk_buf = &mut buf[offset..end];
            let result = self.run(
                BlockOp::Read,
                start + u64::from(done),
                chunk,
                chunk_buf.as_mut_ptr() as usize,
                chunk_buf.len(),
            )?;
            if result == KernelError::Busy.as_i32() {
                return Err(KernelError::Busy);
            }
            if result < 0 {
                return Err(KernelError::Io);
            }
            done += chunk;
        }
        debug_assert_eq!(done as usize * BLOCK_SECTOR_SIZE, bytes);
        Ok(())
    }

    /// 连续写多个扇区; 按驱动 `blk_max_sectors` 分块.
    pub(crate) fn write_sectors(&self, start: u64, count: u32, buf: &[u8]) -> KernelResult<()> {
        let bytes = super::super::checked_block_bytes(count, buf.len())?;
        if start.checked_add(u64::from(count)).is_none() {
            return Err(KernelError::InvalidArgument);
        }
        let max_sectors = u32::from(self.max_sectors);
        let mut done = 0u32;
        while done < count {
            let chunk = (count - done).min(max_sectors);
            let offset = done as usize * BLOCK_SECTOR_SIZE;
            let end = offset + chunk as usize * BLOCK_SECTOR_SIZE;
            let chunk_buf = &buf[offset..end];
            let result = self.run(
                BlockOp::Write,
                start + u64::from(done),
                chunk,
                chunk_buf.as_ptr() as usize,
                chunk_buf.len(),
            )?;
            if result == KernelError::Busy.as_i32() {
                return Err(KernelError::Busy);
            }
            if result < 0 {
                return Err(KernelError::Io);
            }
            done += chunk;
        }
        debug_assert_eq!(done as usize * BLOCK_SECTOR_SIZE, bytes);
        Ok(())
    }

    /// 查询硬件在位; 复合设备会经子盘 `egdf_blk_is_present` 汇总.
    pub(crate) fn is_present(&self) -> bool {
        if in_irq_context() {
            return false;
        }
        self.driver
            .with_ref(|dev| dev.blk_is_present())
            .unwrap_or(false)
    }

    /// 总扇区数 (注册时快照; 块设备容量在生命周期内不变).
    pub(crate) fn total_sectors(&self) -> u64 {
        self.total_sectors
    }

    /// 是否建立了请求队列; 复合设备为 `false`.
    #[cfg(test)]
    pub(crate) fn has_queue(&self) -> bool {
        self.queue.is_some()
    }

    /// 测试用: 读取注册期固定的调度策略.
    #[cfg(test)]
    pub(crate) fn policy(&self) -> Option<BlockPolicy> {
        self.queue
            .as_ref()
            .map(|queue| match &queue.block_queue.lock().pending {
                PendingQueue::Fifo(_) => BlockPolicy::None,
                PendingQueue::Deadline(_) => BlockPolicy::Deadline,
            })
    }

    /// 未完成请求数; 复合设备返回当前直接调用数.
    pub(crate) fn outstanding(&self) -> u32 {
        match &self.queue {
            Some(queue) => queue.outstanding(),
            None => self.active.load(Ordering::Relaxed),
        }
    }

    /// 启动期 QD 探针: 一次性入队 `count` 个单扇区读, 由 runner 按
    /// `queue_depth` 批量下发, 返回 `(提交数, 成功完成数)`.
    ///
    /// 仅 `ahci-qd-probe` 诊断 feature 编译; 用于在 QEMU 真盘上证明
    /// "队列积压 → 批派发 → AHCI NCQ 多 tag 同时完成" 的整链.
    #[cfg(feature = "ahci-qd-probe")]
    pub fn qd_probe(&self, count: u16) -> (u32, u32) {
        let Some(queue) = &self.queue else {
            return (0, 0);
        };
        let depth = usize::from(self.queue_depth)
            .min(usize::from(count))
            .min(BLOCK_BATCH_MAX);
        if depth == 0 {
            return (0, 0);
        }
        let mut buffers = alloc::vec![alloc::vec![0u8; BLOCK_SECTOR_SIZE]; depth];
        let start = self
            .total_sectors
            .saturating_sub(u64::try_from(depth).unwrap_or(u64::MAX) + 1);
        let mut completions = Vec::with_capacity(depth);
        for (index, buffer) in buffers.iter_mut().enumerate() {
            let lba = start + u64::try_from(index).unwrap_or(u64::MAX);
            if let Ok(completion) = queue.submit_probe(
                BlockOp::Read,
                lba,
                1,
                buffer.as_mut_ptr() as usize,
                BLOCK_SECTOR_SIZE,
            ) {
                completions.push(completion);
            }
        }
        self.drain(queue);
        let submitted = u32::try_from(completions.len()).unwrap_or(u32::MAX);
        let completed = completions.iter().filter(|c| c.wait() == 0).count();
        (submitted, u32::try_from(completed).unwrap_or(u32::MAX))
    }

    /// 设备移除时失败队列中的待执行请求; 在飞请求由 `Arc` 保活到返回.
    pub(crate) fn remove(&self) {
        if let Some(queue) = &self.queue {
            queue.remove();
        }
    }

    /// 提交并执行一个请求; runner 会继续排空队列中的其他请求.
    pub(super) fn run(
        &self,
        op: BlockOp,
        lba: u64,
        sectors: u32,
        buf_addr: usize,
        buf_len: usize,
    ) -> KernelResult<i32> {
        // 驱动锁是睡眠锁 (`sync::Mutex`); 中断上下文不能进入 B-02 的
        // 同步 I/O 路径, 明确返回 Busy 而不是在 IRQ 中 yield.
        if in_irq_context() {
            return Err(KernelError::Busy);
        }

        let Some(queue) = &self.queue else {
            self.active.fetch_add(1, Ordering::Relaxed);
            let result = self
                .driver
                .with_mut(|dev| execute_request(dev, op, lba, sectors, buf_addr, buf_len))
                .ok_or(KernelError::Io);
            self.active.fetch_sub(1, Ordering::Relaxed);
            return result;
        };

        // 无竞争快路径: 仅单命令设备保留旧路径的延迟; 批量设备 (B-04)
        // 首个请求也走 runner, 否则会在旧路径里同步占住驱动锁, 把
        // 后续请求堵在队列里, QD 永远到不了 1 以上.
        if self.queue_depth == 1 && queue.try_direct()? {
            let result = self
                .driver
                .with_mut(|dev| execute_request(dev, op, lba, sectors, buf_addr, buf_len))
                .unwrap_or(KernelError::Io.as_i32());
            if queue.end_direct() {
                self.drain(queue);
            }
            return Ok(result);
        }

        let (completion, runner) = queue.submit(op, lba, sectors, buf_addr, buf_len)?;
        if runner {
            self.drain(queue);
        }
        Ok(completion.wait())
    }

    /// 批量排空循环: 每批请求都在队列锁外调用驱动 (B-04).
    ///
    /// 驱动一次可接纳至多 `queue_depth` 个请求; AHCI NCQ 用同一次调用
    /// 把多个 FPDMA 命令下发到硬件. 队列的 deadline/Flush 选择仍由
    /// `BlockQueue` 单点决定, 批内顺序就是派发顺序.
    pub(super) fn drain(&self, queue: &BlockQueue) {
        loop {
            let mut batch = queue.next_batch(usize::from(self.queue_depth));
            if batch.is_empty() {
                return;
            }

            let count = batch.len;
            let mut requests: [BlockBatchRequest; BLOCK_BATCH_MAX] =
                core::array::from_fn(|_| BlockBatchRequest::new(BlockBatchOp::Flush, 0, 0, 0, 0));
            for (index, request) in requests.iter_mut().take(count).enumerate() {
                let queued = batch.requests[index]
                    .as_ref()
                    .expect("批量槽位在派发前必然已填充");
                let op = match queued.op {
                    BlockOp::Read => BlockBatchOp::Read,
                    BlockOp::Write => BlockBatchOp::Write,
                    BlockOp::Flush => BlockBatchOp::Flush,
                };
                *request = BlockBatchRequest::new(
                    op,
                    queued.lba,
                    queued.sectors,
                    queued.buf_addr,
                    queued.buf_len,
                );
            }

            let begin = self
                .driver
                .with_mut(|dev| dev.blk_batch_begin(&mut requests[..count]));
            let driver_ok = match begin {
                None => false,
                Some(None) => true,
                Some(Some(mut wait)) => {
                    // 关键: 驱动锁已在 `with_mut` 返回时释放; 等待与收尾都
                    // 不持 `BLOCK_DRIVER.block_driver`. 队列单 runner 已保证
                    // 同一设备不会并发进入 `finish`; 驱动实现负责自己的
                    // 内部串行化 (AHCI 用 `AHCI_CONTROLLERS`).
                    let completed = wait.wait();
                    wait.finish(&mut requests[..count], completed);
                    true
                }
            };

            for (index, request) in requests.iter().take(count).enumerate() {
                let queued = batch.take(index);
                let result = if driver_ok {
                    request.result
                } else {
                    KernelError::Io.as_i32()
                };
                queue.complete(&queued, result);
            }
        }
    }
}

/// 按操作类型重建缓冲区并调用驱动.
///
/// # Safety
///
/// `buf_addr`/`buf_len` 来自同步调用者当前栈帧或堆对象, 调用者在
/// `BlockCompletion::wait` 返回前不会释放或改写该区间; 同一请求只会
/// 被单 runner 执行一次. 读路径要求区间可写, 写路径只读.
pub(super) fn execute_request(
    driver: &mut dyn BlockDevice,
    op: BlockOp,
    lba: u64,
    sectors: u32,
    buf_addr: usize,
    buf_len: usize,
) -> i32 {
    if op == BlockOp::Flush {
        return driver.blk_flush();
    }
    if sectors == 1 {
        return match op {
            BlockOp::Read => {
                // SAFETY: 见函数文档; 读路径需要可写缓冲区.
                let buf = unsafe { core::slice::from_raw_parts_mut(buf_addr as *mut u8, buf_len) };
                driver.blk_read(lba, buf)
            }
            BlockOp::Write => {
                // SAFETY: 见函数文档; 写路径只读缓冲区, 不得通过该引用写入.
                let buf = unsafe { core::slice::from_raw_parts(buf_addr as *const u8, buf_len) };
                driver.blk_write(lba, buf)
            }
            BlockOp::Flush => driver.blk_flush(),
        };
    }

    match op {
        BlockOp::Read => {
            // SAFETY: 见函数文档; 读路径需要可写缓冲区.
            let buf = unsafe { core::slice::from_raw_parts_mut(buf_addr as *mut u8, buf_len) };
            driver.blk_read_multi(lba, buf)
        }
        BlockOp::Write => {
            // SAFETY: 见函数文档; 写路径只读缓冲区, 不得通过该引用写入.
            let buf = unsafe { core::slice::from_raw_parts(buf_addr as *const u8, buf_len) };
            driver.blk_write_multi(lba, buf)
        }
        BlockOp::Flush => driver.blk_flush(),
    }
}
