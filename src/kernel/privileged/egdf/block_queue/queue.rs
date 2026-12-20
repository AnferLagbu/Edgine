//! 模块 `queue`。

use super::deadline::{PendingQueue, deadline_timeout};
use super::{
    Arc, BLOCK_BATCH_MAX, BLOCK_QUEUE_DEPTH, BlockOp, IrqSpinLock, KernelError, KernelResult,
    get_time_ms, in_irq_context, process_get_current_pid, scheduler_unblock,
};
use super::{BlockCompletion, BlockPolicy, BlockRequest};

/// 一次待提交的块 I/O 参数; 只用于把参数打包穿过队列入口.
#[derive(Clone, Copy)]
pub(super) struct BlockSubmission {
    pub(super) op: BlockOp,
    pub(super) lba: u64,
    pub(super) sectors: u32,
    pub(super) buf_addr: usize,
    pub(super) buf_len: usize,
}

/// 从队列取出的一批请求 (B-04).
///
/// 用定长数组承载, 保证在 `BLOCK_QUEUE.block_queue` 自旋锁内取出请求时
/// 不触发堆分配.
pub(crate) struct BlockBatch {
    pub(super) requests: [Option<BlockRequest>; BLOCK_BATCH_MAX],
    pub(super) len: usize,
}

impl BlockBatch {
    pub(super) fn new() -> Self {
        Self {
            requests: core::array::from_fn(|_| None),
            len: 0,
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub(super) fn push(&mut self, request: BlockRequest) {
        debug_assert!(self.len < BLOCK_BATCH_MAX);
        self.requests[self.len] = Some(request);
        self.len = self.len.saturating_add(1);
    }

    pub(super) fn take(&mut self, index: usize) -> BlockRequest {
        self.requests[index]
            .take()
            .expect("批量槽位在取下前必然已填充")
    }
}

/// 每设备请求队列 (单 runner; 策略在创建时固定).
pub(super) struct BlockQueueInner {
    pub(super) pending: PendingQueue,
    pub(super) running: bool,
    pub(super) removed: bool,
    pub(super) next_id: u64,
    pub(super) in_flight: u32,
}

impl BlockQueueInner {
    pub(super) fn new(policy: BlockPolicy) -> Self {
        Self {
            pending: PendingQueue::new(policy),
            running: false,
            removed: false,
            next_id: 1,
            in_flight: 0,
        }
    }

    #[cfg(test)]
    pub(super) fn pick_next(&mut self, now: u64) -> Option<BlockRequest> {
        self.pending.pick_next(now)
    }

    /// 取一批可连续下发的请求.
    ///
    /// Flush 必须独占一批: 一旦取到 Flush 立即结束本批, 且后续数据请求
    /// 不得越过它. 该约束由 `pick_next_batch` 的 `allow_flush` 参数执行.
    pub(super) fn pick_batch(&mut self, now: u64, max: usize) -> BlockBatch {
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
    pub(super) fn fail_pending(&mut self, pids: &mut [u32; BLOCK_QUEUE_DEPTH]) -> usize {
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
    pub(super) block_queue: IrqSpinLock<BlockQueueInner>,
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
    pub(super) fn submit_probe(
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
    pub(super) fn submit_test_at(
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

    pub(super) fn submit_inner(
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
    pub(super) fn next_request_at(&self, now_ms: u64) -> Option<BlockRequest> {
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

    pub(super) fn next_batch_at(&self, now_ms: u64, max: usize) -> BlockBatch {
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
    pub(super) fn fail_removed(&self) {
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
