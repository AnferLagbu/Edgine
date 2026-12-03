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

/// `deadline` 的到期候选; 只携带选择所需的只读字段.
#[derive(Clone, Copy)]
struct DeadlineCandidate {
    op: BlockOp,
    lba: u64,
    id: u64,
    deadline_ms: u64,
}

/// 机械盘 `deadline` 精简队列.
///
/// 读/写各一棵 `lba -> FIFO` 的 `BTreeMap`; 同一 LBA 的请求仍按提交
/// 顺序留在 FIFO 内。`*_expiry` 只做 "最早到期" 索引, 不复制请求体。
/// `read_cursor` / `write_cursor` 是 C-LOOK 的单向扫描指针:
/// 从当前 LBA 向上找, 到顶后回卷到最小 LBA。
struct DeadlineQueue {
    reads: BTreeMap<u64, VecDeque<BlockRequest>>,
    writes: BTreeMap<u64, VecDeque<BlockRequest>>,
    flushes: VecDeque<BlockRequest>,
    read_expiry: BTreeMap<(u64, u64), u64>,
    write_expiry: BTreeMap<(u64, u64), u64>,
    read_cursor: u64,
    write_cursor: u64,
    reads_since_write: usize,
    len: usize,
}

impl DeadlineQueue {
    fn new() -> Self {
        Self {
            reads: BTreeMap::new(),
            writes: BTreeMap::new(),
            flushes: VecDeque::new(),
            read_expiry: BTreeMap::new(),
            write_expiry: BTreeMap::new(),
            read_cursor: 0,
            write_cursor: 0,
            reads_since_write: 0,
            len: 0,
        }
    }

    fn len(&self) -> usize {
        self.len
    }

    fn map(&self, op: BlockOp) -> &BTreeMap<u64, VecDeque<BlockRequest>> {
        debug_assert!(matches!(op, BlockOp::Read | BlockOp::Write));
        if op == BlockOp::Write {
            &self.writes
        } else {
            &self.reads
        }
    }

    fn map_mut(&mut self, op: BlockOp) -> &mut BTreeMap<u64, VecDeque<BlockRequest>> {
        debug_assert!(matches!(op, BlockOp::Read | BlockOp::Write));
        if op == BlockOp::Write {
            &mut self.writes
        } else {
            &mut self.reads
        }
    }

    fn expiry(&self, op: BlockOp) -> &BTreeMap<(u64, u64), u64> {
        debug_assert!(matches!(op, BlockOp::Read | BlockOp::Write));
        if op == BlockOp::Write {
            &self.write_expiry
        } else {
            &self.read_expiry
        }
    }

    fn expiry_mut(&mut self, op: BlockOp) -> &mut BTreeMap<(u64, u64), u64> {
        debug_assert!(matches!(op, BlockOp::Read | BlockOp::Write));
        if op == BlockOp::Write {
            &mut self.write_expiry
        } else {
            &mut self.read_expiry
        }
    }

    fn push(&mut self, request: BlockRequest) {
        let id = request.id;
        let deadline_ms = request.deadline_ms;
        match request.op {
            BlockOp::Read | BlockOp::Write => {
                let op = request.op;
                let lba = request.lba;
                self.map_mut(op).entry(lba).or_default().push_back(request);
                self.expiry_mut(op).insert((deadline_ms, id), lba);
            }
            BlockOp::Flush => self.flushes.push_back(request),
        }
        self.len = self.len.saturating_add(1);
    }

    /// 同一区间上是否还有更早提交的读/写; 有则当前请求不能越过它.
    ///
    /// 判定按半开区间 `[lba, lba + sectors)` 做重叠检查, 不只比较起始
    /// LBA; 这是 B-00 模型冻结的依赖口径. 队列深度固定 256, 线性扫描
    /// 有界, 且选择路径不持有驱动锁.
    fn blocked_by_earlier(&self, request: &BlockRequest) -> bool {
        let end = request
            .lba
            .saturating_add(u64::from(request.sectors.max(1)));
        self.reads
            .values()
            .chain(self.writes.values())
            .any(|queue| {
                queue.iter().any(|other| {
                    let other_end = other.lba.saturating_add(u64::from(other.sectors.max(1)));
                    other.id < request.id && other.lba < end && request.lba < other_end
                })
            })
    }

    /// 取某 op 在 LBA 上的队首; 只应由 `peek_ready` 选中的请求调用.
    fn take_front(&mut self, op: BlockOp, lba: u64) -> Option<BlockRequest> {
        let request = {
            let map = self.map_mut(op);
            let queue = map.get_mut(&lba)?;
            let request = queue.pop_front()?;
            if queue.is_empty() {
                map.remove(&lba);
            }
            request
        };
        self.expiry_mut(op)
            .remove(&(request.deadline_ms, request.id));
        self.len = self.len.saturating_sub(1);
        let next = lba.saturating_add(u64::from(request.sectors.max(1)));
        match op {
            BlockOp::Read => self.read_cursor = next,
            BlockOp::Write => self.write_cursor = next,
            BlockOp::Flush => {}
        }
        Some(request)
    }

    /// 从 cursor 开始找同 op 的队首, 到顶后回卷. 只返回可直接执行的 LBA.
    fn peek_ready(&self, op: BlockOp, cursor: u64, max_seq: u64) -> Option<u64> {
        let map = self.map(op);
        for &lba in map
            .range(cursor..)
            .map(|(lba, _)| lba)
            .chain(map.range(..cursor).map(|(lba, _)| lba))
        {
            let Some(front) = map.get(&lba).and_then(VecDeque::front) else {
                continue;
            };
            if front.id >= max_seq || self.blocked_by_earlier(front) {
                continue;
            }
            return Some(lba);
        }
        None
    }

    /// 某个 op 中最早到期且可执行的请求.
    fn expired_in(&self, op: BlockOp, now: u64, max_seq: u64) -> Option<DeadlineCandidate> {
        for (&(deadline_ms, id), &lba) in self.expiry(op).range(..=(now, u64::MAX)) {
            if id >= max_seq {
                continue;
            }
            let Some(front) = self.map(op).get(&lba).and_then(VecDeque::front) else {
                continue;
            };
            if front.id != id || self.blocked_by_earlier(front) {
                continue;
            }
            return Some(DeadlineCandidate {
                op,
                lba,
                id,
                deadline_ms,
            });
        }
        None
    }

    fn pick_expired(&self, now: u64, max_seq: u64) -> Option<DeadlineCandidate> {
        match (
            self.expired_in(BlockOp::Read, now, max_seq),
            self.expired_in(BlockOp::Write, now, max_seq),
        ) {
            (Some(read), Some(write)) => {
                if (read.deadline_ms, read.id) <= (write.deadline_ms, write.id) {
                    Some(read)
                } else {
                    Some(write)
                }
            }
            (Some(read), None) => Some(read),
            (None, Some(write)) => Some(write),
            (None, None) => None,
        }
    }

    /// 最早入队的 Flush 之前是否还有未完成的读/写; 有则 Flush 暂不可下发.
    /// B-00 模型把 Flush 冻结为全屏障, 因此读写都算.
    fn has_pending_before(&self, flush_id: u64) -> bool {
        self.reads
            .values()
            .chain(self.writes.values())
            .any(|queue| queue.front().is_some_and(|request| request.id < flush_id))
    }

    fn take_flush(&mut self) -> Option<BlockRequest> {
        let request = self.flushes.pop_front()?;
        self.len = self.len.saturating_sub(1);
        Some(request)
    }

    #[cfg(test)]
    fn pick_next(&mut self, now: u64) -> Option<BlockRequest> {
        self.pick_next_impl(now, true)
    }

    /// 批量派发选择: `allow_flush == false` 时不允许把 Flush 与数据请求
    /// 放进同一批, 保证屏障仍按"此前写全部完成"语义下发.
    fn pick_next_batch(&mut self, now: u64, allow_flush: bool) -> Option<BlockRequest> {
        self.pick_next_impl(now, allow_flush)
    }

    fn pick_next_impl(&mut self, now: u64, allow_flush: bool) -> Option<BlockRequest> {
        let flush_id = self.flushes.front().map(|request| request.id);
        if let Some(flush_id) = flush_id
            && !self.has_pending_before(flush_id)
        {
            return if allow_flush { self.take_flush() } else { None };
        }
        let max_seq = flush_id.unwrap_or(u64::MAX);

        if let Some(candidate) = self.pick_expired(now, max_seq) {
            // 到期读可以插队, 但仍受写饥饿守卫约束: 连续读达到批次上限
            // 且已有可执行写时, 先放写, 否则持续读压力会绕过正常路径守卫.
            if candidate.op == BlockOp::Read
                && self.reads_since_write >= DEADLINE_READ_BATCH
                && let Some(lba) = self.peek_ready(BlockOp::Write, self.write_cursor, max_seq)
            {
                let request = self.take_front(BlockOp::Write, lba);
                if request.is_some() {
                    self.reads_since_write = 0;
                }
                return request;
            }
            let request = self.take_front(candidate.op, candidate.lba);
            if request.is_some() {
                match candidate.op {
                    BlockOp::Read => {
                        self.reads_since_write = self.reads_since_write.saturating_add(1);
                    }
                    BlockOp::Write => self.reads_since_write = 0,
                    BlockOp::Flush => {}
                }
            }
            return request;
        }

        let read = self.peek_ready(BlockOp::Read, self.read_cursor, max_seq);
        let write = self.peek_ready(BlockOp::Write, self.write_cursor, max_seq);

        if let Some(lba) = read
            && (write.is_none() || self.reads_since_write < DEADLINE_READ_BATCH)
        {
            let request = self.take_front(BlockOp::Read, lba);
            if request.is_some() {
                self.reads_since_write = self.reads_since_write.saturating_add(1);
            }
            return request;
        }
        if let Some(lba) = write {
            let request = self.take_front(BlockOp::Write, lba);
            if request.is_some() {
                self.reads_since_write = 0;
            }
            return request;
        }
        if let Some(lba) = read {
            return self.take_front(BlockOp::Read, lba);
        }
        None
    }

    /// 移除路径: 任取一个待执行请求; 顺序无关, 但必须同步清掉到期索引.
    fn pop_any(&mut self) -> Option<BlockRequest> {
        if let Some(request) = self.flushes.pop_front() {
            self.len = self.len.saturating_sub(1);
            return Some(request);
        }
        let lba = self
            .reads
            .keys()
            .next()
            .copied()
            .or_else(|| self.writes.keys().next().copied())?;
        let op = if self.reads.contains_key(&lba) {
            BlockOp::Read
        } else {
            BlockOp::Write
        };
        self.take_front(op, lba)
    }
}

/// 策略容器: 只有创建时选择一次, 之后不切换.
enum PendingQueue {
    Fifo(VecDeque<BlockRequest>),
    Deadline(DeadlineQueue),
}

impl PendingQueue {
    fn new(policy: BlockPolicy) -> Self {
        match policy {
            BlockPolicy::None => Self::Fifo(VecDeque::new()),
            BlockPolicy::Deadline => Self::Deadline(DeadlineQueue::new()),
        }
    }

    fn len(&self) -> usize {
        match self {
            Self::Fifo(queue) => queue.len(),
            Self::Deadline(queue) => queue.len(),
        }
    }

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn push(&mut self, request: BlockRequest) {
        match self {
            Self::Fifo(queue) => queue.push_back(request),
            Self::Deadline(queue) => queue.push(request),
        }
    }

    #[cfg(test)]
    fn pick_next(&mut self, now: u64) -> Option<BlockRequest> {
        match self {
            Self::Fifo(queue) => queue.pop_front(),
            Self::Deadline(queue) => queue.pick_next(now),
        }
    }

    /// 批量派发选择; `allow_flush == false` 时遇到队首 Flush 即停批.
    fn pick_next_batch(&mut self, now: u64, allow_flush: bool) -> Option<BlockRequest> {
        match self {
            Self::Fifo(queue) => {
                if !allow_flush
                    && queue
                        .front()
                        .is_some_and(|request| request.op == BlockOp::Flush)
                {
                    None
                } else {
                    queue.pop_front()
                }
            }
            Self::Deadline(queue) => queue.pick_next_batch(now, allow_flush),
        }
    }

    fn pop_any(&mut self) -> Option<BlockRequest> {
        match self {
            Self::Fifo(queue) => queue.pop_front(),
            Self::Deadline(queue) => queue.pop_any(),
        }
    }
}

/// 按操作类型取默认截止期; Flush 使用写侧预算, 但实际优先由屏障规则处理.
const fn deadline_timeout(op: BlockOp) -> u64 {
    match op {
        BlockOp::Read => DEADLINE_READ_MS,
        BlockOp::Write | BlockOp::Flush => DEADLINE_WRITE_MS,
    }
}

/// 一次待提交的块 I/O 参数; 只用于把参数打包穿过队列入口.
#[derive(Clone, Copy)]
struct BlockSubmission {
    op: BlockOp,
    lba: u64,
    sectors: u32,
    buf_addr: usize,
    buf_len: usize,
}

/// 从队列取出的一批请求 (B-04).
///
/// 用定长数组承载, 保证在 `BLOCK_QUEUE.block_queue` 自旋锁内取出请求时
/// 不触发堆分配.
pub(crate) struct BlockBatch {
    requests: [Option<BlockRequest>; BLOCK_BATCH_MAX],
    len: usize,
}

impl BlockBatch {
    fn new() -> Self {
        Self {
            requests: core::array::from_fn(|_| None),
            len: 0,
        }
    }

    fn is_empty(&self) -> bool {
        self.len == 0
    }

    fn push(&mut self, request: BlockRequest) {
        debug_assert!(self.len < BLOCK_BATCH_MAX);
        self.requests[self.len] = Some(request);
        self.len = self.len.saturating_add(1);
    }

    fn take(&mut self, index: usize) -> BlockRequest {
        self.requests[index]
            .take()
            .expect("批量槽位在取下前必然已填充")
    }
}

/// 每设备请求队列 (单 runner; 策略在创建时固定).
struct BlockQueueInner {
    pending: PendingQueue,
    running: bool,
    removed: bool,
    next_id: u64,
    in_flight: u32,
}

impl BlockQueueInner {
    fn new(policy: BlockPolicy) -> Self {
        Self {
            pending: PendingQueue::new(policy),
            running: false,
            removed: false,
            next_id: 1,
            in_flight: 0,
        }
    }

    #[cfg(test)]
    fn pick_next(&mut self, now: u64) -> Option<BlockRequest> {
        self.pending.pick_next(now)
    }

    /// 取一批可连续下发的请求.
    ///
    /// Flush 必须独占一批: 一旦取到 Flush 立即结束本批, 且后续数据请求
    /// 不得越过它. 该约束由 `pick_next_batch` 的 `allow_flush` 参数执行.
    fn pick_batch(&mut self, now: u64, max: usize) -> BlockBatch {
        let mut batch = BlockBatch::new();
        let mut allow_flush = true;
        while batch.len < max {
            let Some(request) = self.pending.pick_next_batch(now, allow_flush) else {
                break;
            };
            let is_flush = request.op == BlockOp::Flush;
            batch.push(request);
            if is_flush {
                break;
            }
            allow_flush = false;
        }
        batch
    }

    /// 失败全部待执行请求, 把需要唤醒的 pid 写入定长数组 (锁内不分配).
    fn fail_pending(&mut self, pids: &mut [u32; BLOCK_QUEUE_DEPTH]) -> usize {
        let mut count = 0usize;
        while let Some(request) = self.pending.pop_any() {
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
    /// 创建 `none` (FIFO) 队列; 仅测试走此入口, 生产按能力选择策略.
    #[cfg(test)]
    pub(crate) fn new() -> Self {
        Self::new_with_policy(BlockPolicy::None)
    }

    /// 按注册期固定的策略创建队列; 不做运行时切换.
    pub(crate) fn new_with_policy(policy: BlockPolicy) -> Self {
        Self {
            block_queue: IrqSpinLock::named_lazy(
                "BLOCK_QUEUE.block_queue",
                BlockQueueInner::new(policy),
            ),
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

    /// 结束一次 `try_direct` 直通; 返回是否还有并发提交者留下的待执行请求.
    ///
    /// 空队列时不构造 `BlockBatch` (32 槽定长数组的零初始化会抬高 QD1
    /// 快路径延迟); 只有确有 pending 时才让调用方进入批量排空.
    pub(crate) fn end_direct(&self) -> bool {
        let mut inner = self.block_queue.lock();
        if inner.pending.is_empty() {
            inner.running = false;
            inner.in_flight = 0;
            false
        } else {
            true
        }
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
        self.submit_inner(
            BlockSubmission {
                op,
                lba,
                sectors,
                buf_addr,
                buf_len,
            },
            can_block,
            get_time_ms().unwrap_or(0),
        )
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
        self.submit_inner(
            BlockSubmission {
                op,
                lba,
                sectors,
                buf_addr,
                buf_len,
            },
            can_block,
            get_time_ms().unwrap_or(0),
        )
    }

    /// QD32 启动探针专用入队: 跳过 pid 0 的 "只有一个 runner" 限制.
    ///
    /// 生产 I/O 不允许 pid 0 排队后忙等; 探针在启动上下文一次性放入整批
    /// 请求, 由同一调用者立刻 `drain`, 不会进入 `BlockCompletion::wait`
    /// 的睡眠路径.
    #[cfg(feature = "ahci-qd-probe")]
    fn submit_probe(
        &self,
        op: BlockOp,
        lba: u64,
        sectors: u32,
        buf_addr: usize,
        buf_len: usize,
    ) -> KernelResult<Arc<BlockCompletion>> {
        let (completion, _runner) = self.submit_inner(
            BlockSubmission {
                op,
                lba,
                sectors,
                buf_addr,
                buf_len,
            },
            true,
            get_time_ms().unwrap_or(0),
        )?;
        Ok(completion)
    }

    /// 测试专用: 用显式时钟构造截止期, 使到期路径可确定性重放.
    #[cfg(test)]
    fn submit_test_at(
        &self,
        op: BlockOp,
        lba: u64,
        sectors: u32,
        buf_addr: usize,
        buf_len: usize,
        can_block: bool,
        now_ms: u64,
    ) -> KernelResult<(Arc<BlockCompletion>, bool)> {
        self.submit_inner(
            BlockSubmission {
                op,
                lba,
                sectors,
                buf_addr,
                buf_len,
            },
            can_block,
            now_ms,
        )
    }

    fn submit_inner(
        &self,
        submission: BlockSubmission,
        can_block: bool,
        now_ms: u64,
    ) -> KernelResult<(Arc<BlockCompletion>, bool)> {
        let BlockSubmission {
            op,
            lba,
            sectors,
            buf_addr,
            buf_len,
        } = submission;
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
        let deadline_ms = now_ms.saturating_add(deadline_timeout(op));
        inner.pending.push(BlockRequest {
            id,
            op,
            lba,
            sectors,
            buf_addr,
            buf_len,
            deadline_ms,
            completion: Arc::clone(&completion),
        });
        Ok((completion, runner))
    }

    /// 取下一个请求; 队列已移除或为空时结束本轮 runner.
    ///
    /// 移除路径会把所有待执行请求标记为 `Busy` 并收集 pid, 锁外统一唤醒.
    #[cfg(test)]
    pub(crate) fn next_request(&self) -> Option<BlockRequest> {
        self.next_request_at(get_time_ms().unwrap_or(0))
    }

    /// 显式时钟入口; 生产 `next_request` 用墙钟, 单测可确定性重放到期路径.
    #[cfg(test)]
    fn next_request_at(&self, now_ms: u64) -> Option<BlockRequest> {
        {
            let mut inner = self.block_queue.lock();
            if inner.removed {
                drop(inner);
                self.fail_removed();
                return None;
            }
            if let Some(request) = inner.pick_next(now_ms) {
                inner.in_flight = 1;
                return Some(request);
            }
            inner.running = false;
            inner.in_flight = 0;
        }
        None
    }

    /// 取下一批请求; 队列已移除或为空时结束本轮 runner.
    ///
    /// 与 [`BlockQueue::next_request`] 的区别: 本入口一次可取出至多
    /// `max` 个请求, 由驱动用 `blk_execute_batch` 一次下发 (B-04).
    /// 队列锁只覆盖取出动作, 驱动调用在锁外.
    pub(crate) fn next_batch(&self, max: usize) -> BlockBatch {
        self.next_batch_at(get_time_ms().unwrap_or(0), max)
    }

    fn next_batch_at(&self, now_ms: u64, max: usize) -> BlockBatch {
        {
            let mut inner = self.block_queue.lock();
            if inner.removed {
                drop(inner);
                self.fail_removed();
                return BlockBatch::new();
            }
            let batch = inner.pick_batch(now_ms, max.min(BLOCK_BATCH_MAX));
            if batch.is_empty() {
                inner.running = false;
                inner.in_flight = 0;
                return batch;
            }
            inner.in_flight = u32::try_from(batch.len).unwrap_or(u32::MAX);
            batch
        }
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

    /// 标记请求完成并发布结果; `in_flight` 在队列锁内递减.
    pub(crate) fn complete(&self, request: &BlockRequest, result: i32) {
        debug_assert_ne!(request.id, 0, "请求 id 由队列分配且永不为 0");
        let wake_pid = request.completion.complete(result);
        {
            let mut inner = self.block_queue.lock();
            inner.in_flight = inner.in_flight.saturating_sub(1);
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
    /// 注册时固定的硬件在飞请求上限 (B-04; 非批量设备为 1).
    queue_depth: u16,
    active: AtomicU32,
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
    fn drain(&self, queue: &BlockQueue) {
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
fn execute_request(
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

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::boxed::Box;

    struct MockBlock {
        composite: bool,
        rotational: bool,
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

        fn blk_is_rotational(&self) -> bool {
            self.rotational
        }
    }

    /// 测试辅助: 取一个请求并立即完成, 让下一次选择回到 `in_flight == 0`.
    fn take(queue: &BlockQueue, now_ms: u64) -> BlockRequest {
        let request = queue.next_request_at(now_ms).expect("队列应还有请求");
        queue.complete(&request, 0);
        request
    }

    /// B-04: 单次可取出多个请求, 完成计数按个递减.
    #[test]
    fn test_batch_dispatch_multiple_requests() {
        let queue = BlockQueue::new();
        let mut completions = Vec::new();
        for lba in [10u64, 11, 12] {
            let (completion, runner) = queue
                .submit_test(BlockOp::Read, lba, 1, 0, BLOCK_SECTOR_SIZE, true)
                .expect("请求应入队");
            assert_eq!(runner, lba == 10, "仅首个提交者成为 runner");
            completions.push(completion);
        }

        let mut batch = queue.next_batch(4);
        assert_eq!(batch.len, 3, "一次取满三个可派发请求");
        assert_eq!(queue.outstanding(), 3, "批量在飞计数应为 3");
        for index in 0..3 {
            let request = batch.take(index);
            assert_eq!(request.lba, 10 + index as u64);
            queue.complete(&request, 0);
        }
        assert_eq!(queue.outstanding(), 0);
        assert!(queue.next_batch(4).is_empty());
        for completion in completions {
            assert_eq!(completion.try_result(), Some(0));
        }
    }

    /// B-04: Flush 不与数据请求同批, 且后续数据不得越过屏障.
    #[test]
    fn test_batch_stops_at_flush_barrier() {
        let queue = BlockQueue::new();
        let (first, _) = queue
            .submit_test(BlockOp::Read, 1, 1, 0, BLOCK_SECTOR_SIZE, true)
            .expect("读应入队");
        let (flush, _) = queue
            .submit_test(BlockOp::Flush, 0, 0, 0, 0, true)
            .expect("Flush 应入队");
        let (last, _) = queue
            .submit_test(BlockOp::Read, 2, 1, 0, BLOCK_SECTOR_SIZE, true)
            .expect("屏障后读应入队");

        let mut batch = queue.next_batch(4);
        assert_eq!(batch.len, 1, "Flush 前只允许一个数据请求");
        let request = batch.take(0);
        assert_eq!(request.op, BlockOp::Read);
        queue.complete(&request, 0);

        let mut batch = queue.next_batch(4);
        assert_eq!(batch.len, 1, "Flush 必须独占一批");
        let request = batch.take(0);
        assert_eq!(request.op, BlockOp::Flush);
        queue.complete(&request, 0);

        let mut batch = queue.next_batch(4);
        assert_eq!(batch.len, 1, "屏障后读在下一批下发");
        let request = batch.take(0);
        assert_eq!(request.lba, 2);
        queue.complete(&request, 0);

        assert_eq!(first.try_result(), Some(0));
        assert_eq!(flush.try_result(), Some(0));
        assert_eq!(last.try_result(), Some(0));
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
        let normal: &'static mut dyn BlockDevice = Box::leak(Box::new(MockBlock {
            composite: false,
            rotational: false,
        }));
        let normal_handle = BlockHandle::new(normal);
        assert!(normal_handle.has_queue(), "单盘应建立 BlockQueue");

        let composite: &'static mut dyn BlockDevice = Box::leak(Box::new(MockBlock {
            composite: true,
            rotational: false,
        }));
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

    /// `end_direct` 空队列直接收口, 有并发 pending 时交给批量排空.
    #[test]
    fn test_end_direct_clears_idle_but_keeps_pending() {
        let queue = BlockQueue::new();
        assert!(queue.try_direct().expect("空闲队列应允许直通"));
        assert!(!queue.end_direct(), "无 pending 时应直接收口");
        assert_eq!(queue.outstanding(), 0);

        assert!(queue.try_direct().expect("收口后应可再次直通"));
        let (_completion, runner) = queue
            .submit_test(BlockOp::Read, 3, 1, 0, BLOCK_SECTOR_SIZE, true)
            .expect("直通期间的竞争请求应入队");
        assert!(!runner);
        assert!(queue.end_direct(), "有 pending 时应转入批量排空");
        assert_eq!(queue.outstanding(), 2, "直通与 pending 都仍在飞");

        let mut batch = queue.next_batch(1);
        assert_eq!(batch.len, 1);
        let request = batch.take(0);
        queue.complete(&request, 0);
        assert_eq!(queue.outstanding(), 0);
    }

    fn deadline_queue() -> BlockQueue {
        BlockQueue::new_with_policy(BlockPolicy::Deadline)
    }

    fn submit_at(queue: &BlockQueue, op: BlockOp, lba: u64, now_ms: u64) -> Arc<BlockCompletion> {
        submit_range_at(queue, op, lba, 1, now_ms)
    }

    fn submit_range_at(
        queue: &BlockQueue,
        op: BlockOp,
        lba: u64,
        sectors: u32,
        now_ms: u64,
    ) -> Arc<BlockCompletion> {
        let (completion, _) = queue
            .submit_test_at(op, lba, sectors, 0, BLOCK_SECTOR_SIZE, true, now_ms)
            .expect("deadline 请求应入队");
        completion
    }

    /// C-LOOK 批内方向: 从 cursor 向大 LBA 扫描, 到顶后回卷.
    #[test]
    fn test_deadline_clook_direction_and_wrap() {
        let queue = deadline_queue();
        for lba in [300, 100, 500] {
            submit_at(&queue, BlockOp::Read, lba, 0);
        }
        assert_eq!(take(&queue, 0).lba, 100, "首次扫描从最小 LBA 开始");
        assert_eq!(take(&queue, 0).lba, 300, "沿 C-LOOK 向大 LBA 推进");
        assert_eq!(take(&queue, 0).lba, 500, "继续向大 LBA 推进");
        submit_at(&queue, BlockOp::Read, 50, 0);
        assert_eq!(take(&queue, 0).lba, 50, "到顶后必须回卷到最小 LBA");
        assert!(queue.next_request_at(0).is_none(), "队列应已排空");
    }

    /// 到期请求优先于 C-LOOK 扫描位置; 同 deadline 按提交 id 稳定.
    #[test]
    fn test_deadline_expired_request_jumps_scan() {
        let queue = deadline_queue();
        submit_at(&queue, BlockOp::Read, 300, 0); // deadline = 500
        submit_at(&queue, BlockOp::Read, 100, 400); // deadline = 900
        assert_eq!(
            take(&queue, 501).lba,
            300,
            "已到期的远端 LBA 必须先于扫描位置 100 执行"
        );
        assert_eq!(take(&queue, 502).lba, 100, "到期请求之后恢复正常扫描");
    }

    /// 连续 16 个读后必须放行一个写, 防止持续读压力饿死写.
    #[test]
    fn test_deadline_write_starvation_guard() {
        let queue = deadline_queue();
        for lba in 0..20 {
            submit_at(&queue, BlockOp::Read, lba, 0);
        }
        submit_at(&queue, BlockOp::Write, 1_000, 0);
        for expected in 0..DEADLINE_READ_BATCH {
            assert_eq!(
                take(&queue, 600).lba,
                expected as u64,
                "读批次内应按 C-LOOK 放行读"
            );
        }
        assert_eq!(
            take(&queue, 600).lba,
            1_000,
            "第 17 个选择必须放行写, 即使读已到期也不能继续饿死"
        );
        assert_eq!(take(&queue, 600).lba, 16, "写后续继续按 cursor 扫描读");
    }

    /// 同 LBA 的读写在两个 op 树之间仍保持提交顺序.
    #[test]
    fn test_deadline_same_lba_ordering_across_ops() {
        let queue = deadline_queue();
        let write = submit_at(&queue, BlockOp::Write, 42, 0);
        let read = submit_at(&queue, BlockOp::Read, 42, 0);

        assert_eq!(
            take(&queue, 0).op,
            BlockOp::Write,
            "后提交的读不得越过同 LBA 的先提交写"
        );
        assert_eq!(take(&queue, 0).op, BlockOp::Read);
        assert_eq!(write.try_result(), Some(0));
        assert_eq!(read.try_result(), Some(0));
    }

    /// 不同起始 LBA 的重叠区间也必须保持提交顺序.
    #[test]
    fn test_deadline_overlapping_ranges_preserve_order() {
        let queue = deadline_queue();
        submit_range_at(&queue, BlockOp::Write, 10, 4, 0);
        submit_range_at(&queue, BlockOp::Read, 12, 1, 0);
        assert_eq!(take(&queue, 0).op, BlockOp::Write, "重叠后读必须等先写");
        assert_eq!(take(&queue, 0).lba, 12);
    }

    /// Flush 是全屏障: 此前读写全部完成, 完成前不得放行其后写.
    #[test]
    fn test_deadline_flush_is_a_full_barrier() {
        let queue = deadline_queue();
        submit_at(&queue, BlockOp::Read, 30, 0);
        submit_at(&queue, BlockOp::Write, 10, 0);
        submit_at(&queue, BlockOp::Flush, 0, 0);
        submit_at(&queue, BlockOp::Write, 20, 0);

        assert_eq!(take(&queue, 0).op, BlockOp::Read, "先排空 Flush 前读");
        assert_eq!(take(&queue, 0).op, BlockOp::Write, "再排空 Flush 前写");
        assert_eq!(
            take(&queue, 0).op,
            BlockOp::Flush,
            "此前读写完成后 Flush 才能下发"
        );
        let after = take(&queue, 0);
        assert_eq!(after.op, BlockOp::Write, "Flush 完成前不得下发其后写");
        assert_eq!(after.lba, 20);
        assert!(queue.next_request_at(0).is_none());
    }

    /// Flush 之后的高优先级读也不能越过屏障.
    #[test]
    fn test_deadline_flush_blocks_later_high_priority_read() {
        let queue = deadline_queue();
        submit_at(&queue, BlockOp::Write, 100, 0);
        submit_at(&queue, BlockOp::Flush, 0, 0);
        submit_at(&queue, BlockOp::Read, 5, 0);

        assert_eq!(take(&queue, 0).op, BlockOp::Write, "Flush 前写必须先完成");
        assert_eq!(take(&queue, 0).op, BlockOp::Flush);
        assert_eq!(
            take(&queue, 0).op,
            BlockOp::Read,
            "Flush 后的读只能在 Flush 完成后执行"
        );
        assert!(queue.next_request_at(0).is_none());
    }

    /// deadline 队列的移除路径也要失败所有读写与 Flush 请求.
    #[test]
    fn test_deadline_remove_fails_all_pending() {
        let queue = deadline_queue();
        let read = submit_at(&queue, BlockOp::Read, 1, 0);
        let write = submit_at(&queue, BlockOp::Write, 2, 0);
        let flush = submit_at(&queue, BlockOp::Flush, 0, 0);
        queue.remove();
        for completion in [&read, &write, &flush] {
            assert_eq!(completion.try_result(), Some(KernelError::Busy.as_i32()));
        }
        assert_eq!(queue.outstanding(), 0);
    }

    /// 随机混合读写序列: 同 LBA 顺序保持, 每个请求恰好完成一次.
    #[test]
    fn test_deadline_random_sequence_preserves_lba_order() {
        let queue = deadline_queue();
        let mut seed = 0x1234_5678_9ABC_DEF0u64;
        let mut expected = Vec::new();
        for index in 0..128 {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            let lba = (seed >> 32) % 16;
            let op = if seed & 1 == 0 {
                BlockOp::Read
            } else {
                BlockOp::Write
            };
            submit_at(&queue, op, lba, 0);
            expected.push((index as u64 + 1, op, lba));
        }

        let mut actual = Vec::new();
        while let Some(request) = queue.next_request_at(0) {
            queue.complete(&request, 0);
            actual.push((request.id, request.op, request.lba));
        }
        assert_eq!(actual.len(), expected.len(), "不得丢失或重复请求");
        for request in &actual {
            assert_eq!(
                expected
                    .iter()
                    .filter(|candidate| candidate.0 == request.0)
                    .count(),
                1,
                "请求 id 必须恰好出现一次"
            );
        }

        // 实际顺序中同 LBA 的 id 必须递增.
        for left in 0..actual.len() {
            for right in left + 1..actual.len() {
                if actual[left].2 == actual[right].2 {
                    assert!(
                        actual[left].0 < actual[right].0,
                        "调度器不得重排同 LBA 请求"
                    );
                }
            }
        }
    }

    /// 机械盘注册时固定 deadline; 非旋转介质保持 none.
    #[test]
    fn test_handle_policy_follows_rotational_capability() {
        let hdd: &'static mut dyn BlockDevice = Box::leak(Box::new(MockBlock {
            composite: false,
            rotational: true,
        }));
        assert_eq!(BlockHandle::new(hdd).policy(), Some(BlockPolicy::Deadline));

        let ssd: &'static mut dyn BlockDevice = Box::leak(Box::new(MockBlock {
            composite: false,
            rotational: false,
        }));
        assert_eq!(BlockHandle::new(ssd).policy(), Some(BlockPolicy::None));
    }

    struct FlushMock {
        calls: Arc<AtomicU32>,
    }

    impl BlockDevice for FlushMock {
        fn blk_read(&mut self, _sector: u64, _buf: &mut [u8]) -> i32 {
            0
        }

        fn blk_write(&mut self, _sector: u64, _buf: &[u8]) -> i32 {
            0
        }

        fn blk_flush(&mut self) -> i32 {
            self.calls.fetch_add(1, Ordering::Relaxed);
            0
        }

        fn blk_is_present(&self) -> bool {
            true
        }

        fn blk_total_sectors(&self) -> u64 {
            8
        }
    }

    /// 句柄 flush 直达驱动默认/覆盖实现.
    #[test]
    fn test_handle_flush_reaches_driver() {
        let calls = Arc::new(AtomicU32::new(0));
        let dev: &'static mut dyn BlockDevice = Box::leak(Box::new(FlushMock {
            calls: Arc::clone(&calls),
        }));
        let handle = BlockHandle::new(dev);
        assert_eq!(handle.flush(), 0);
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }
}
