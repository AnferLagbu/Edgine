//! 模块 `deadline`。

use super::{
    BTreeMap, BlockOp, DEADLINE_READ_BATCH, DEADLINE_READ_MS, DEADLINE_WRITE_MS, VecDeque,
};
use super::{BlockPolicy, BlockRequest};

/// `deadline` 的到期候选; 只携带选择所需的只读字段.
#[derive(Clone, Copy)]
pub(super) struct DeadlineCandidate {
    pub(super) op: BlockOp,
    pub(super) lba: u64,
    pub(super) id: u64,
    pub(super) deadline_ms: u64,
}

/// 机械盘 `deadline` 精简队列.
///
/// 读/写各一棵 `lba -> FIFO` 的 `BTreeMap`; 同一 LBA 的请求仍按提交
/// 顺序留在 FIFO 内。`*_expiry` 只做 "最早到期" 索引, 不复制请求体。
/// `read_cursor` / `write_cursor` 是 C-LOOK 的单向扫描指针:
/// 从当前 LBA 向上找, 到顶后回卷到最小 LBA。
pub(super) struct DeadlineQueue {
    pub(super) reads: BTreeMap<u64, VecDeque<BlockRequest>>,
    pub(super) writes: BTreeMap<u64, VecDeque<BlockRequest>>,
    pub(super) flushes: VecDeque<BlockRequest>,
    pub(super) read_expiry: BTreeMap<(u64, u64), u64>,
    pub(super) write_expiry: BTreeMap<(u64, u64), u64>,
    pub(super) read_cursor: u64,
    pub(super) write_cursor: u64,
    pub(super) reads_since_write: usize,
    pub(super) len: usize,
}

impl DeadlineQueue {
    pub(super) fn new() -> Self {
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

    pub(super) fn len(&self) -> usize {
        self.len
    }

    pub(super) fn map(&self, op: BlockOp) -> &BTreeMap<u64, VecDeque<BlockRequest>> {
        debug_assert!(matches!(op, BlockOp::Read | BlockOp::Write));
        if op == BlockOp::Write {
            &self.writes
        } else {
            &self.reads
        }
    }

    pub(super) fn map_mut(&mut self, op: BlockOp) -> &mut BTreeMap<u64, VecDeque<BlockRequest>> {
        debug_assert!(matches!(op, BlockOp::Read | BlockOp::Write));
        if op == BlockOp::Write {
            &mut self.writes
        } else {
            &mut self.reads
        }
    }

    pub(super) fn expiry(&self, op: BlockOp) -> &BTreeMap<(u64, u64), u64> {
        debug_assert!(matches!(op, BlockOp::Read | BlockOp::Write));
        if op == BlockOp::Write {
            &self.write_expiry
        } else {
            &self.read_expiry
        }
    }

    pub(super) fn expiry_mut(&mut self, op: BlockOp) -> &mut BTreeMap<(u64, u64), u64> {
        debug_assert!(matches!(op, BlockOp::Read | BlockOp::Write));
        if op == BlockOp::Write {
            &mut self.write_expiry
        } else {
            &mut self.read_expiry
        }
    }

    pub(super) fn push(&mut self, request: BlockRequest) {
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
    pub(super) fn blocked_by_earlier(&self, request: &BlockRequest) -> bool {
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
    pub(super) fn take_front(&mut self, op: BlockOp, lba: u64) -> Option<BlockRequest> {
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
    pub(super) fn peek_ready(&self, op: BlockOp, cursor: u64, max_seq: u64) -> Option<u64> {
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
    pub(super) fn expired_in(
        &self,
        op: BlockOp,
        now: u64,
        max_seq: u64,
    ) -> Option<DeadlineCandidate> {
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

    pub(super) fn pick_expired(&self, now: u64, max_seq: u64) -> Option<DeadlineCandidate> {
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
    pub(super) fn has_pending_before(&self, flush_id: u64) -> bool {
        self.reads
            .values()
            .chain(self.writes.values())
            .any(|queue| queue.front().is_some_and(|request| request.id < flush_id))
    }

    pub(super) fn take_flush(&mut self) -> Option<BlockRequest> {
        let request = self.flushes.pop_front()?;
        self.len = self.len.saturating_sub(1);
        Some(request)
    }

    #[cfg(test)]
    pub(super) fn pick_next(&mut self, now: u64) -> Option<BlockRequest> {
        self.pick_next_impl(now, true)
    }

    /// 批量派发选择: `allow_flush == false` 时不允许把 Flush 与数据请求
    /// 放进同一批, 保证屏障仍按"此前写全部完成"语义下发.
    pub(super) fn pick_next_batch(&mut self, now: u64, allow_flush: bool) -> Option<BlockRequest> {
        self.pick_next_impl(now, allow_flush)
    }

    pub(super) fn pick_next_impl(&mut self, now: u64, allow_flush: bool) -> Option<BlockRequest> {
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
    pub(super) fn pop_any(&mut self) -> Option<BlockRequest> {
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
pub(super) enum PendingQueue {
    Fifo(VecDeque<BlockRequest>),
    Deadline(DeadlineQueue),
}

impl PendingQueue {
    pub(super) fn new(policy: BlockPolicy) -> Self {
        match policy {
            BlockPolicy::None => Self::Fifo(VecDeque::new()),
            BlockPolicy::Deadline => Self::Deadline(DeadlineQueue::new()),
        }
    }

    pub(super) fn len(&self) -> usize {
        match self {
            Self::Fifo(queue) => queue.len(),
            Self::Deadline(queue) => queue.len(),
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub(super) fn push(&mut self, request: BlockRequest) {
        match self {
            Self::Fifo(queue) => queue.push_back(request),
            Self::Deadline(queue) => queue.push(request),
        }
    }

    #[cfg(test)]
    pub(super) fn pick_next(&mut self, now: u64) -> Option<BlockRequest> {
        match self {
            Self::Fifo(queue) => queue.pop_front(),
            Self::Deadline(queue) => queue.pick_next(now),
        }
    }

    /// 批量派发选择; `allow_flush == false` 时遇到队首 Flush 即停批.
    pub(super) fn pick_next_batch(&mut self, now: u64, allow_flush: bool) -> Option<BlockRequest> {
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

    pub(super) fn pop_any(&mut self) -> Option<BlockRequest> {
        match self {
            Self::Fifo(queue) => queue.pop_front(),
            Self::Deadline(queue) => queue.pop_any(),
        }
    }
}

/// 按操作类型取默认截止期; Flush 使用写侧预算, 但实际优先由屏障规则处理.
pub(super) const fn deadline_timeout(op: BlockOp) -> u64 {
    match op {
        BlockOp::Read => DEADLINE_READ_MS,
        BlockOp::Write | BlockOp::Flush => DEADLINE_WRITE_MS,
    }
}
