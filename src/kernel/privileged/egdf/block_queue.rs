//! EGDF 块设备请求队列与驱动句柄 (B-02).
//!
//! 本模块只做三件事:
//! - 每设备一个 `BlockQueue`: 保存待执行请求, 选出一个 runner 串行执行;
//! - `BlockCompletion`: 同步调用者的完成等待, 用完成标记 + 调度器阻塞/唤醒;
//! - [`BlockHandle`]: 把 "队列 + 驱动互斥 + 能力快照" 绑成一个稳定句柄,
//!   供 EGDF 在释放 `EGDF_DEVICES` 锁后使用.
//!
//! 当前策略是 `none` (FIFO, 不重排). B-03 的 `deadline` 只需替换
//! `BlockQueueInner::pick_next` 的选择逻辑, 不改 EGDF 入口.

use alloc::collections::VecDeque;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};

use super::{BLOCK_SECTOR_SIZE, BlockDevice};
use crate::privileged::error::{KernelError, KernelResult};
use crate::privileged::proc::{
    BlockReason, process_get_current_pid, scheduler_block, scheduler_unblock, scheduler_yield_ex,
};
use crate::privileged::sync::{IrqSpinLock, Mutex, in_irq_context};

/// 每设备队列的最大未完成请求数 (含在飞请求).
pub(crate) const BLOCK_QUEUE_DEPTH: usize = 256;

/// 块请求操作类型.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum BlockOp {
    /// 读.
    Read,
    /// 写.
    Write,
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
    /// 完成对象.
    pub(crate) completion: Arc<BlockCompletion>,
}

/// 每设备请求队列 (FIFO, 单 runner).
struct BlockQueueInner {
    pending: VecDeque<BlockRequest>,
    running: bool,
    removed: bool,
    next_id: u64,
    in_flight: u32,
}

impl BlockQueueInner {
    const fn new() -> Self {
        Self {
            pending: VecDeque::new(),
            running: false,
            removed: false,
            next_id: 1,
            in_flight: 0,
        }
    }

    /// `none` 策略: 取队首.
    fn pick_next(&mut self) -> Option<BlockRequest> {
        self.pending.pop_front()
    }

    /// 失败全部待执行请求, 把需要唤醒的 pid 写入定长数组 (锁内不分配).
    fn fail_pending(&mut self, pids: &mut [u32; BLOCK_QUEUE_DEPTH]) -> usize {
        let mut count = 0usize;
        while let Some(request) = self.pending.pop_front() {
            if let Some(pid) = request.completion.complete(KernelError::Busy.as_i32())
                && count < pids.len()
            {
                pids[count] = pid;
                count += 1;
            }
        }
        count
    }
}

/// 块设备请求队列.
pub(crate) struct BlockQueue {
    block_queue: IrqSpinLock<BlockQueueInner>,
}

impl BlockQueue {
    /// 创建空队列; `BLOCK_QUEUE` 是锁序表登记的 level 14 类.
    pub(crate) const fn new() -> Self {
        Self {
            block_queue: IrqSpinLock::named_lazy("BLOCK_QUEUE.block_queue", BlockQueueInner::new()),
        }
    }

    /// 无竞争快路径: 队列完全空闲时由当前调用者直接执行一次驱动调用,
    /// 不分配完成对象、不把请求放进 `VecDeque`. 仅当队列已有 pending /
    /// runner / in-flight 时返回 `false`, 调用方改走 [`BlockQueue::submit`].
    ///
    /// 直接执行期间 `running=true`、`in_flight=1`, 其他提交者会正常入队并
    /// 等待; 调用方执行完必须调用 [`BlockHandle::drain`] 排空这些请求.
    pub(crate) fn try_direct(&self) -> KernelResult<bool> {
        let mut inner = self.block_queue.lock();
        if inner.removed {
            return Err(KernelError::Busy);
        }
        if inner.running || inner.in_flight != 0 || !inner.pending.is_empty() {
            return Ok(false);
        }
        inner.running = true;
        inner.in_flight = 1;
        Ok(true)
    }

    /// 入队一个请求, 返回 (完成对象, 是否由本调用者担任 runner).
    ///
    /// 无进程上下文 (pid 0 / 中断) 只能在队列完全空闲时成为 runner;
    /// 否则立即返回 `Busy`, 避免无法睡眠的调用方排队后永久自旋.
    pub(crate) fn submit(
        &self,
        op: BlockOp,
        lba: u64,
        sectors: u32,
        buf_addr: usize,
        buf_len: usize,
    ) -> KernelResult<(Arc<BlockCompletion>, bool)> {
        // 生产内核的 pid 0 / 中断上下文不能睡眠, 只允许空闲队列直通;
        // host-test 没有真实调度器且测试线程并发共享同一设备, 允许排队后
        // 忙等完成 (仅测试构建, 生产二进制不启用 host-test feature).
        let can_block =
            !in_irq_context() && (process_get_current_pid() != 0 || cfg!(feature = "host-test"));
        self.submit_inner(op, lba, sectors, buf_addr, buf_len, can_block)
    }

    /// 单元测试入口: 显式指定调用方能否阻塞, 以便在 host 侧 pid 0 环境
    /// 构造多请求队列; 生产路径只经 [`BlockQueue::submit`].
    #[cfg(test)]
    pub(crate) fn submit_test(
        &self,
        op: BlockOp,
        lba: u64,
        sectors: u32,
        buf_addr: usize,
        buf_len: usize,
        can_block: bool,
    ) -> KernelResult<(Arc<BlockCompletion>, bool)> {
        self.submit_inner(op, lba, sectors, buf_addr, buf_len, can_block)
    }

    fn submit_inner(
        &self,
        op: BlockOp,
        lba: u64,
        sectors: u32,
        buf_addr: usize,
        buf_len: usize,
        can_block: bool,
    ) -> KernelResult<(Arc<BlockCompletion>, bool)> {
        let mut inner = self.block_queue.lock();

        if inner.removed {
            return Err(KernelError::Busy);
        }

        let outstanding = inner
            .pending
            .len()
            .saturating_add(usize::try_from(inner.in_flight).unwrap_or(usize::MAX));
        if outstanding >= BLOCK_QUEUE_DEPTH {
            return Err(KernelError::Busy);
        }
        if !can_block && (outstanding != 0 || inner.running) {
            return Err(KernelError::Busy);
        }

        let id = inner.next_id;
        inner.next_id = inner.next_id.wrapping_add(1).max(1);
        let completion = Arc::new(BlockCompletion::new());
        let runner = !inner.running;
        if runner {
            inner.running = true;
        }
        inner.pending.push_back(BlockRequest {
            id,
            op,
            lba,
            sectors,
            buf_addr,
            buf_len,
            completion: Arc::clone(&completion),
        });
        Ok((completion, runner))
    }

    /// 取下一个请求; 队列已移除或为空时结束本轮 runner.
    ///
    /// 移除路径会把所有待执行请求标记为 `Busy` 并收集 pid, 锁外统一唤醒.
    pub(crate) fn next_request(&self) -> Option<BlockRequest> {
        {
            let mut inner = self.block_queue.lock();
            if inner.removed {
                drop(inner);
                self.fail_removed();
                return None;
            }
            if let Some(request) = inner.pick_next() {
                inner.in_flight = 1;
                return Some(request);
            }
            inner.running = false;
            inner.in_flight = 0;
        }
        None
    }

    /// 移除路径专用: 失败全部待执行请求并唤醒; 仅此路径分配 pid 数组,
    /// 避免正常 `next_request` 每次为零长唤醒表付 1 KiB 清零成本.
    fn fail_removed(&self) {
        let mut pids = [0u32; BLOCK_QUEUE_DEPTH];
        let pid_count = {
            let mut inner = self.block_queue.lock();
            let count = inner.fail_pending(&mut pids);
            inner.running = false;
            inner.in_flight = 0;
            count
        };
        for &pid in &pids[..pid_count] {
            scheduler_unblock(pid);
        }
    }

    /// 标记请求完成并发布结果; `in_flight` 在队列锁内归零.
    pub(crate) fn complete(&self, request: &BlockRequest, result: i32) {
        debug_assert_ne!(request.id, 0, "请求 id 由队列分配且永不为 0");
        let wake_pid = request.completion.complete(result);
        {
            let mut inner = self.block_queue.lock();
            inner.in_flight = 0;
        }
        if let Some(pid) = wake_pid {
            scheduler_unblock(pid);
        }
    }

    /// 移除队列: 后续提交返回 `Busy`, 所有待执行请求失败并唤醒.
    pub(crate) fn remove(&self) {
        let mut pids = [0u32; BLOCK_QUEUE_DEPTH];
        let pid_count = {
            let mut inner = self.block_queue.lock();
            if inner.removed {
                return;
            }
            inner.removed = true;
            inner.fail_pending(&mut pids)
        };
        for &pid in &pids[..pid_count] {
            scheduler_unblock(pid);
        }
    }

    /// 未完成请求数 (待执行 + 在飞).
    pub(crate) fn outstanding(&self) -> u32 {
        let inner = self.block_queue.lock();
        u32::try_from(
            inner
                .pending
                .len()
                .saturating_add(usize::try_from(inner.in_flight).unwrap_or(usize::MAX)),
        )
        .unwrap_or(u32::MAX)
    }
}

/// 单盘驱动互斥槽: `BLOCK_DRIVER.block_driver` 只包住一次驱动调用.
struct BlockDriver {
    block_driver: Mutex<Option<&'static mut dyn BlockDevice>>,
}

impl BlockDriver {
    fn new(dev: &'static mut dyn BlockDevice) -> Self {
        Self {
            block_driver: Mutex::named("BLOCK_DRIVER.block_driver", Some(dev)),
        }
    }
}

/// 复合设备串行门: 复合设备不建立队列, 用 `COMPOSITE_DRIVER.composite_dev`
/// 把父请求串行化. 持本锁只会向下进入子盘的 `BLOCK_QUEUE` /
/// `BLOCK_DRIVER`, 不会反向取父锁.
struct CompositeDriver {
    composite_dev: Mutex<Option<&'static mut dyn BlockDevice>>,
}

impl CompositeDriver {
    fn new(dev: &'static mut dyn BlockDevice) -> Self {
        Self {
            composite_dev: Mutex::named("COMPOSITE_DRIVER.composite_dev", Some(dev)),
        }
    }
}

/// 驱动访问方式: 单盘走队列 + 驱动锁, 复合设备直接串行门.
enum DriverSlot {
    Normal(BlockDriver),
    Composite(CompositeDriver),
}

impl DriverSlot {
    fn with_mut<R>(&self, f: impl FnOnce(&mut dyn BlockDevice) -> R) -> Option<R> {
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

    fn with_ref<R>(&self, f: impl FnOnce(&dyn BlockDevice) -> R) -> Option<R> {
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
    driver: DriverSlot,
    queue: Option<BlockQueue>,
    total_sectors: u64,
    max_sectors: u16,
    active: AtomicU32,
}

impl BlockHandle {
    /// 从注册入口的 `&'static mut` 建立句柄.
    ///
    /// 复合设备 (`blk_is_composite() == true`) 不建立自己的请求队列:
    /// 其 `blk_read/blk_write` 仍在 EGDF 入口直接调用, 向下拆分后由
    /// 子盘各自入队. 单盘建立 FIFO 队列.
    pub(crate) fn new(dev: &'static mut dyn BlockDevice) -> Self {
        let composite = dev.blk_is_composite();
        let max_sectors = dev.blk_max_sectors().max(1);
        let total_sectors = dev.blk_total_sectors();
        let driver = if composite {
            DriverSlot::Composite(CompositeDriver::new(dev))
        } else {
            DriverSlot::Normal(BlockDriver::new(dev))
        };
        let queue = if composite {
            None
        } else {
            Some(BlockQueue::new())
        };
        Self {
            driver,
            queue,
            total_sectors,
            max_sectors,
            active: AtomicU32::new(0),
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
        let bytes = super::checked_block_bytes(count, buf.len())?;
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
        let bytes = super::checked_block_bytes(count, buf.len())?;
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

    /// 未完成请求数; 复合设备返回当前直接调用数.
    pub(crate) fn outstanding(&self) -> u32 {
        match &self.queue {
            Some(queue) => queue.outstanding(),
            None => self.active.load(Ordering::Relaxed),
        }
    }

    /// 设备移除时失败队列中的待执行请求; 在飞请求由 `Arc` 保活到返回.
    pub(crate) fn remove(&self) {
        if let Some(queue) = &self.queue {
            queue.remove();
        }
    }

    /// 提交并执行一个请求; runner 会继续排空队列中的其他请求.
    fn run(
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

        // 无竞争快路径: 队列空闲时直接执行, 保留旧路径的延迟; 有竞争时
        // 才分配完成对象并入队, 由 runner 串行排空.
        if queue.try_direct()? {
            let result = self
                .driver
                .with_mut(|dev| execute_request(dev, op, lba, sectors, buf_addr, buf_len))
                .unwrap_or(KernelError::Io.as_i32());
            self.drain(queue);
            return Ok(result);
        }

        let (completion, runner) = queue.submit(op, lba, sectors, buf_addr, buf_len)?;
        if runner {
            self.drain(queue);
        }
        Ok(completion.wait())
    }

    /// 单 runner 排空循环: 每个请求都在队列锁外调用驱动.
    fn drain(&self, queue: &BlockQueue) {
        while let Some(request) = queue.next_request() {
            let result = self
                .driver
                .with_mut(|dev| execute_request_from_request(dev, &request))
                .unwrap_or(KernelError::Io.as_i32());
            queue.complete(&request, result);
        }
    }
}

/// 从请求字段执行一次驱动调用; 缓冲区生命周期由同步调用者保证.
fn execute_request_from_request(driver: &mut dyn BlockDevice, request: &BlockRequest) -> i32 {
    execute_request(
        driver,
        request.op,
        request.lba,
        request.sectors,
        request.buf_addr,
        request.buf_len,
    )
}

/// 按操作类型重建缓冲区并调用驱动.
///
/// # Safety
///
/// `buf_addr`/`buf_len` 来自同步调用者当前栈帧或堆对象, 调用者在
/// `BlockCompletion::wait` 返回前不会释放或改写该区间; 同一请求只会
/// 被单 runner 执行一次. 读路径要求区间可写, 写路径只读.
fn execute_request(
    driver: &mut dyn BlockDevice,
    op: BlockOp,
    lba: u64,
    sectors: u32,
    buf_addr: usize,
    buf_len: usize,
) -> i32 {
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
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::boxed::Box;

    struct MockBlock {
        composite: bool,
    }

    impl BlockDevice for MockBlock {
        fn blk_read(&mut self, _sector: u64, _buf: &mut [u8]) -> i32 {
            0
        }

        fn blk_write(&mut self, _sector: u64, _buf: &[u8]) -> i32 {
            0
        }

        fn blk_is_present(&self) -> bool {
            true
        }

        fn blk_total_sectors(&self) -> u64 {
            8
        }

        fn blk_is_composite(&self) -> bool {
            self.composite
        }
    }

    /// `none` 基线: 请求按提交顺序出队, 完成后计数归零.
    #[test]
    fn test_none_queue_fifo_and_completion() {
        let queue = BlockQueue::new();
        let (first, first_runner) = queue
            .submit_test(BlockOp::Read, 10, 1, 0, BLOCK_SECTOR_SIZE, true)
            .expect("首个请求应入队");
        assert!(first_runner, "空队列的首个提交者应成为 runner");
        let (second, second_runner) = queue
            .submit_test(BlockOp::Write, 20, 1, 0, BLOCK_SECTOR_SIZE, true)
            .expect("第二个请求应入队");
        assert!(!second_runner, "已有 runner 时不应重复选 runner");
        let (third, third_runner) = queue
            .submit_test(BlockOp::Read, 30, 1, 0, BLOCK_SECTOR_SIZE, true)
            .expect("第三个请求应入队");
        assert!(!third_runner);

        assert_eq!(queue.outstanding(), 3);

        let request = queue.next_request().expect("应取到首个请求");
        assert_eq!(request.lba, 10, "FIFO 必须按提交顺序出队");
        queue.complete(&request, 0);
        assert_eq!(first.try_result(), Some(0));

        let request = queue.next_request().expect("应取到第二个请求");
        assert_eq!(request.lba, 20);
        queue.complete(&request, KernelError::Io.as_i32());
        assert_eq!(second.try_result(), Some(KernelError::Io.as_i32()));

        let request = queue.next_request().expect("应取到第三个请求");
        assert_eq!(request.lba, 30);
        queue.complete(&request, 0);
        assert_eq!(third.try_result(), Some(0));

        assert_eq!(queue.outstanding(), 0);
        assert!(queue.next_request().is_none(), "队列空后 runner 应退出");
    }

    /// 队列容量边界 + 移除失败所有待执行请求.
    #[test]
    fn test_queue_full_and_remove_fails_pending() {
        let queue = BlockQueue::new();
        let mut completions = Vec::new();
        for index in 0..BLOCK_QUEUE_DEPTH {
            let (completion, runner) = queue
                .submit_test(BlockOp::Read, index as u64, 1, 0, BLOCK_SECTOR_SIZE, true)
                .expect("容量内请求应入队");
            assert_eq!(runner, index == 0, "只有首个请求成为 runner");
            completions.push(completion);
        }
        assert!(
            queue
                .submit_test(BlockOp::Read, 999, 1, 0, BLOCK_SECTOR_SIZE, true)
                .is_err(),
            "第 257 个请求必须返回 Busy"
        );

        queue.remove();
        for completion in &completions {
            assert_eq!(
                completion.try_result(),
                Some(KernelError::Busy.as_i32()),
                "移除后所有待执行请求都应以 Busy 完成"
            );
        }
        assert_eq!(queue.outstanding(), 0);
        assert!(
            queue
                .submit_test(BlockOp::Read, 1000, 1, 0, BLOCK_SECTOR_SIZE, true)
                .is_err(),
            "移除后的队列必须拒绝新请求"
        );
        assert!(queue.try_direct().is_err(), "移除后的队列必须拒绝直通");
    }

    /// 无进程上下文只在空闲队列上成为 runner, 不得排队后自旋.
    #[test]
    fn test_nonblocking_submit_rejects_busy_queue() {
        let queue = BlockQueue::new();
        let (_first, runner) = queue
            .submit_test(BlockOp::Read, 0, 1, 0, BLOCK_SECTOR_SIZE, false)
            .expect("空闲队列应允许无进程上下文执行");
        assert!(runner);
        assert!(
            queue
                .submit_test(BlockOp::Read, 1, 1, 0, BLOCK_SECTOR_SIZE, false)
                .is_err(),
            "非阻塞调用方不得在已有 runner 时入队"
        );
    }

    /// 多线程并发提交: 不丢请求、不重复完成、队列计数归零.
    #[test]
    fn test_concurrent_submit_no_loss_or_duplicate() {
        let queue = Arc::new(BlockQueue::new());
        let mut completions = Vec::new();
        std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for thread_index in 0..4u64 {
                let queue = Arc::clone(&queue);
                handles.push(scope.spawn(move || {
                    let mut local = Vec::new();
                    for request_index in 0..32u64 {
                        let (completion, runner) = queue
                            .submit_test(
                                BlockOp::Read,
                                thread_index * 32 + request_index,
                                1,
                                0,
                                BLOCK_SECTOR_SIZE,
                                true,
                            )
                            .expect("并发提交不应失败");
                        local.push(completion);
                        if runner {
                            while let Some(request) = queue.next_request() {
                                queue.complete(&request, 0);
                            }
                        }
                    }
                    local
                }));
            }
            for handle in handles {
                completions.extend(handle.join().expect("提交线程不应 panic"));
            }
        });
        assert_eq!(completions.len(), 128);
        assert!(
            completions
                .iter()
                .all(|completion| completion.try_result() == Some(0)),
            "每个请求都必须恰好完成一次"
        );
        assert_eq!(queue.outstanding(), 0, "并发排空后队列必须归零");
    }

    /// 复合设备不建立调度队列, 但单盘句柄建立 FIFO 队列.
    #[test]
    fn test_composite_handle_has_no_queue() {
        let normal: &'static mut dyn BlockDevice =
            Box::leak(Box::new(MockBlock { composite: false }));
        let normal_handle = BlockHandle::new(normal);
        assert!(normal_handle.has_queue(), "单盘应建立 BlockQueue");

        let composite: &'static mut dyn BlockDevice =
            Box::leak(Box::new(MockBlock { composite: true }));
        let composite_handle = BlockHandle::new(composite);
        assert!(
            !composite_handle.has_queue(),
            "复合设备不得建立自己的调度队列"
        );
        let mut buf = [0u8; BLOCK_SECTOR_SIZE];
        assert_eq!(
            composite_handle.read(0, &mut buf),
            0,
            "复合设备应走直通路径"
        );
    }

    /// 无竞争直通: 空闲队列直接占用一次 in-flight, 竞争请求排队,
    /// 直通结束后由 `next_request` 清空 runner 状态.
    #[test]
    fn test_direct_fast_path_only_when_idle() {
        let queue = BlockQueue::new();
        assert!(queue.try_direct().expect("空闲队列应允许直通"));
        assert_eq!(queue.outstanding(), 1, "直通请求计入在飞");

        let (completion, runner) = queue
            .submit_test(BlockOp::Read, 2, 1, 0, BLOCK_SECTOR_SIZE, true)
            .expect("直通期间竞争请求应入队");
        assert!(!runner, "直通调用者已占用 runner");
        assert_eq!(queue.outstanding(), 2);

        let request = queue.next_request().expect("应取到排队的请求");
        assert_eq!(request.lba, 2);
        queue.complete(&request, 0);
        assert_eq!(completion.try_result(), Some(0));
        assert!(queue.next_request().is_none(), "队列排空后 runner 应退出");
        assert_eq!(queue.outstanding(), 0);

        assert!(queue.try_direct().expect("排空后应可再次直通"));
        assert!(queue.next_request().is_none(), "清空空闲直通状态");
        assert_eq!(queue.outstanding(), 0);
    }
}
