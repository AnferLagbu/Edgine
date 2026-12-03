// SPDX-License-Identifier: MPL-2.0
//! 块层 I/O 调度参考模型（B-00 冻结口径）.
//!
//! 本模块不是生产实现，而是 `docs/plan/block-scheduling-engineering.md` §3 的可执行口径：
//! 后续 `BlockScheduler` 的合并、同 LBA 顺序、Flush 屏障、截止期、写饥饿和
//! C-LOOK 扫描方向以本模型为准，并由 `host-tests/tests/block_sched_model_test.rs` 对拍.
//!
//! 模型固定以下语义：
//!
//! - `Read` / `Write` 必须 `sectors > 0`，且不超过 `max_sectors_per_request`；
//! - 同 LBA / 重叠区间按提交顺序串行，后到的读不能越过先到的写；
//! - `Flush` 是全屏障：屏障前的请求全部完成后才发 flush，flush 完成前不放行
//!   屏障后的请求；
//! - `Deadline` 先放行已到期请求，正常路径按 LBA 单向扫描（C-LOOK 方向）；
//! - 读优先，但连续读达到 `read_batch_limit` 或写等待达到 `write_starve_limit`
//!   时强制放行写；
//! - 合并只发生在同 op、连续 LBA、同侧屏障、总长度不超过 `max_merge_sectors`
//!   的请求之间，且不跨任何已排队区间.
//!
//! // SIMPLIFIED: 模型用线性扫描找到期请求/最左 LBA；生产实现应使用
//! `BTreeMap` 前缀/截止期堆. 影响：仅模型规模 O(n)，不进入内核热路径；
//! 扩展：B-03 生产化时替换，不改变本文件冻结的语义.

use std::collections::{BTreeMap, VecDeque};

/// 默认读截止期（tick）.
pub const DEFAULT_READ_DEADLINE_TICKS: u64 = 500;

/// 默认写截止期（tick）.
pub const DEFAULT_WRITE_DEADLINE_TICKS: u64 = 5_000;

/// 调度策略.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Policy {
    /// 按提交顺序，不重排.
    None,
    /// LBA 有序扫描 + 截止期 + 写饥饿守卫.
    Deadline,
}

/// 请求类型.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestKind {
    /// 读.
    Read,
    /// 写.
    Write,
    /// 写屏障.
    Flush,
}

/// 模型中的单个块请求.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Request {
    /// 请求 id.
    pub id: u64,
    /// 提交序号，用于 FIFO 和同 LBA 依赖判定.
    pub seq: u64,
    /// 起始 LBA.
    pub lba: u64,
    /// 扇区数；`Flush` 为 0.
    pub sectors: u16,
    /// 请求类型.
    pub kind: RequestKind,
    /// 截止期（tick）.
    pub deadline: u64,
}

/// 模型配置.
#[derive(Debug, Clone, Copy)]
pub struct Config {
    /// 调度策略.
    pub policy: Policy,
    /// 每设备最大在飞请求数.
    pub max_in_flight: usize,
    /// 队列容量（排队 + 在飞）.
    pub max_queue_depth: usize,
    /// 单请求最大扇区数.
    pub max_sectors_per_request: u16,
    /// 合并后单请求最大扇区数.
    pub max_merge_sectors: u16,
    /// 读截止期（tick）.
    pub read_deadline_ticks: u64,
    /// 写截止期（tick）.
    pub write_deadline_ticks: u64,
    /// 连续读放行上限.
    pub read_batch_limit: u16,
    /// 写等待上限.
    pub write_starve_limit: u16,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            policy: Policy::Deadline,
            max_in_flight: 32,
            max_queue_depth: 256,
            max_sectors_per_request: 128,
            max_merge_sectors: 128,
            read_deadline_ticks: DEFAULT_READ_DEADLINE_TICKS,
            write_deadline_ticks: DEFAULT_WRITE_DEADLINE_TICKS,
            read_batch_limit: 4,
            write_starve_limit: 4,
        }
    }
}

/// 模型错误.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelError {
    /// 扇区数为 0 或超过单请求上限.
    InvalidSectors,
    /// LBA 加法溢出.
    InvalidLba,
    /// 队列已满.
    QueueFull,
    /// 完成了一个不在飞行的请求.
    UnknownRequest,
    /// 设备已移除.
    DeviceRemoved,
}

/// 模型统计.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stats {
    /// 合并次数.
    pub merged: u64,
    /// 派发次数.
    pub dispatched: u64,
}

/// 块层调度参考模型.
pub struct Model {
    config: Config,
    next_id: u64,
    next_seq: u64,
    now: u64,
    read: BTreeMap<u64, VecDeque<Request>>,
    write: BTreeMap<u64, VecDeque<Request>>,
    flushes: VecDeque<Request>,
    in_flight: Vec<Request>,
    barrier_seq: Option<u64>,
    cursor: u64,
    read_run: u16,
    write_starved: u16,
    stats: Stats,
    removed: bool,
}

impl Model {
    /// 创建模型.
    #[must_use]
    pub fn new(config: Config) -> Self {
        Self {
            config,
            next_id: 1,
            next_seq: 1,
            now: 0,
            read: BTreeMap::new(),
            write: BTreeMap::new(),
            flushes: VecDeque::new(),
            in_flight: Vec::new(),
            barrier_seq: None,
            cursor: 0,
            read_run: 0,
            write_starved: 0,
            stats: Stats::default(),
            removed: false,
        }
    }

    /// 当前 tick.
    #[must_use]
    pub const fn now(&self) -> u64 {
        self.now
    }

    /// 推进 tick.
    pub fn tick(&mut self, ticks: u64) {
        self.now = self.now.saturating_add(ticks);
    }

    /// 提交读/写请求.
    ///
    /// # Errors
    ///
    /// - 扇区数为 0 或超过 `max_sectors_per_request` 时返回 [`ModelError::InvalidSectors`]；
    /// - LBA 加法溢出时返回 [`ModelError::InvalidLba`]；
    /// - 队列满且不能合并时返回 [`ModelError::QueueFull`]；
    /// - 设备已移除时返回 [`ModelError::DeviceRemoved`]。
    pub fn submit(&mut self, kind: RequestKind, lba: u64, sectors: u16) -> Result<u64, ModelError> {
        if self.removed {
            return Err(ModelError::DeviceRemoved);
        }
        if kind == RequestKind::Flush {
            return Err(ModelError::InvalidSectors);
        }
        if sectors == 0 || sectors > self.config.max_sectors_per_request {
            return Err(ModelError::InvalidSectors);
        }
        if lba.checked_add(u64::from(sectors)).is_none() {
            return Err(ModelError::InvalidLba);
        }

        let id = self.alloc_id();
        let seq = self.alloc_seq();
        let deadline = self.now.saturating_add(match kind {
            RequestKind::Read => self.config.read_deadline_ticks,
            RequestKind::Write => self.config.write_deadline_ticks,
            RequestKind::Flush => 0,
        });
        let request = Request {
            id,
            seq,
            lba,
            sectors,
            kind,
            deadline,
        };

        if let Some(target_lba) = self.merge_target(&request) {
            return self.merge_into(target_lba, request);
        }

        if self.pending_len().saturating_add(self.in_flight.len()) >= self.config.max_queue_depth {
            return Err(ModelError::QueueFull);
        }

        self.push_request(request);
        Ok(id)
    }

    /// 提交 Flush 屏障.
    ///
    /// # Errors
    ///
    /// 队列满时返回 [`ModelError::QueueFull`]；设备已移除时返回
    /// [`ModelError::DeviceRemoved`]。
    pub fn submit_flush(&mut self) -> Result<u64, ModelError> {
        if self.removed {
            return Err(ModelError::DeviceRemoved);
        }
        if self.pending_len().saturating_add(self.in_flight.len()) >= self.config.max_queue_depth {
            return Err(ModelError::QueueFull);
        }
        let id = self.alloc_id();
        let seq = self.alloc_seq();
        let request = Request {
            id,
            seq,
            lba: 0,
            sectors: 0,
            kind: RequestKind::Flush,
            deadline: self.now,
        };
        self.flushes.push_back(request);
        if self.barrier_seq.is_none() {
            self.barrier_seq = Some(seq);
        }
        Ok(id)
    }

    /// 按策略派发下一个请求；队列空、队列深度满或被屏障阻塞时返回 `None`.
    pub fn dispatch(&mut self) -> Option<Request> {
        if self.removed || self.in_flight.len() >= self.config.max_in_flight {
            return None;
        }

        if let Some(barrier) = self.barrier_seq {
            if self.has_pending_before(barrier) {
                let request = self.dispatch_policy(Some(barrier))?;
                self.in_flight.push(request);
                self.stats.dispatched = self.stats.dispatched.saturating_add(1);
                return Some(request);
            }
            if self.in_flight.is_empty() {
                let request = *self.flushes.front()?;
                self.in_flight.push(request);
                self.stats.dispatched = self.stats.dispatched.saturating_add(1);
                return Some(request);
            }
            return None;
        }

        let request = self.dispatch_policy(None)?;
        self.in_flight.push(request);
        self.stats.dispatched = self.stats.dispatched.saturating_add(1);
        Some(request)
    }

    /// 完成一个在飞请求.
    ///
    /// # Errors
    ///
    /// `id` 不在飞行集合时返回 [`ModelError::UnknownRequest`]。
    pub fn complete(&mut self, id: u64) -> Result<(), ModelError> {
        let index = self
            .in_flight
            .iter()
            .position(|request| request.id == id)
            .ok_or(ModelError::UnknownRequest)?;
        let request = self.in_flight.remove(index);
        if request.kind == RequestKind::Flush {
            if self
                .flushes
                .front()
                .is_some_and(|flush| flush.id == request.id)
            {
                self.flushes.pop_front();
            }
            self.barrier_seq = self.flushes.front().map(|flush| flush.seq);
            self.read_run = 0;
            self.write_starved = 0;
        }
        Ok(())
    }

    /// 移除设备，失败所有排队/在飞请求，返回被丢弃的请求数.
    pub fn remove(&mut self) -> usize {
        if self.removed {
            return 0;
        }
        self.removed = true;
        let dropped = self.pending_len().saturating_add(self.in_flight.len());
        self.read.clear();
        self.write.clear();
        self.flushes.clear();
        self.in_flight.clear();
        self.barrier_seq = None;
        self.read_run = 0;
        self.write_starved = 0;
        dropped
    }

    /// 设备是否已移除.
    #[must_use]
    pub const fn is_removed(&self) -> bool {
        self.removed
    }

    /// 排队请求数（不含在飞请求）.
    #[must_use]
    pub fn pending_len(&self) -> usize {
        let in_flight_flushes = self
            .in_flight
            .iter()
            .filter(|request| request.kind == RequestKind::Flush)
            .count();
        self.read.values().map(VecDeque::len).sum::<usize>()
            + self.write.values().map(VecDeque::len).sum::<usize>()
            + self.flushes.len().saturating_sub(in_flight_flushes)
    }

    /// 在飞请求数.
    #[must_use]
    pub fn in_flight_len(&self) -> usize {
        self.in_flight.len()
    }

    /// 累计统计.
    #[must_use]
    pub const fn stats(&self) -> Stats {
        self.stats
    }

    fn alloc_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        id
    }

    fn alloc_seq(&mut self) -> u64 {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        seq
    }

    fn push_request(&mut self, request: Request) {
        match request.kind {
            RequestKind::Read => self.read.entry(request.lba).or_default().push_back(request),
            RequestKind::Write => self
                .write
                .entry(request.lba)
                .or_default()
                .push_back(request),
            RequestKind::Flush => self.flushes.push_back(request),
        }
    }

    fn merge_target(&self, new: &Request) -> Option<u64> {
        if new.sectors == 0 || new.kind == RequestKind::Flush {
            return None;
        }
        let map = self.map(new.kind)?;
        if map.contains_key(&new.lba) {
            return None;
        }
        if self.overlaps_any(new) {
            return None;
        }
        for queue in map.values() {
            let Some(request) = queue.front() else {
                continue;
            };
            if request.kind != new.kind {
                continue;
            }
            let Some(end) = request.lba.checked_add(u64::from(request.sectors)) else {
                continue;
            };
            if end != new.lba {
                continue;
            }
            let Some(total) = request.sectors.checked_add(new.sectors) else {
                continue;
            };
            if total > self.config.max_merge_sectors {
                continue;
            }
            if !self.no_flush_between(request.seq, new.seq) {
                continue;
            }
            return Some(request.lba);
        }
        None
    }

    fn merge_into(&mut self, target_lba: u64, new: Request) -> Result<u64, ModelError> {
        let map = match new.kind {
            RequestKind::Read => &mut self.read,
            RequestKind::Write => &mut self.write,
            RequestKind::Flush => return Err(ModelError::InvalidSectors),
        };
        let Some(queue) = map.get_mut(&target_lba) else {
            return Err(ModelError::InvalidSectors);
        };
        let Some(request) = queue.front_mut() else {
            return Err(ModelError::InvalidSectors);
        };
        request.sectors = request
            .sectors
            .checked_add(new.sectors)
            .ok_or(ModelError::InvalidSectors)?;
        request.deadline = request.deadline.min(new.deadline);
        self.stats.merged = self.stats.merged.saturating_add(1);
        Ok(request.id)
    }

    fn dispatch_policy(&mut self, barrier: Option<u64>) -> Option<Request> {
        if self.config.policy == Policy::None {
            let (kind, lba) = self.pick_fifo(barrier)?;
            return self.pop_request(kind, lba);
        }

        if let Some((kind, lba)) = self.pick_expired(barrier) {
            let request = self.pop_request(kind, lba)?;
            self.account_dispatch(request.kind);
            return Some(request);
        }

        let read_ready = self.has_eligible(RequestKind::Read, barrier);
        let write_ready = self.has_eligible(RequestKind::Write, barrier);
        let write_limit = self.config.write_starve_limit.max(1);
        let prefer_write = write_ready
            && (self.write_starved >= write_limit
                || !read_ready
                || self.read_run >= self.config.read_batch_limit.max(1));
        let kind = if prefer_write {
            RequestKind::Write
        } else {
            RequestKind::Read
        };
        let lba = self.pick_sweep(kind, barrier)?;
        let request = self.pop_request(kind, lba)?;
        self.account_dispatch(request.kind);
        Some(request)
    }

    fn account_dispatch(&mut self, kind: RequestKind) {
        if kind == RequestKind::Read {
            self.read_run = self.read_run.saturating_add(1);
            if self.has_eligible(RequestKind::Write, self.barrier_seq) {
                self.write_starved = self.write_starved.saturating_add(1);
            }
        } else if kind == RequestKind::Write {
            self.read_run = 0;
            self.write_starved = 0;
        }
    }

    fn pick_fifo(&self, barrier: Option<u64>) -> Option<(RequestKind, u64)> {
        let mut best: Option<Request> = None;
        for map in [&self.read, &self.write] {
            for queue in map.values() {
                let Some(request) = queue.front() else {
                    continue;
                };
                if !Self::eligible(request, barrier) || self.blocked_by_earlier(request) {
                    continue;
                }
                if best.is_none_or(|current| request.seq < current.seq) {
                    best = Some(*request);
                }
            }
        }
        best.map(|request| (request.kind, request.lba))
    }

    fn pick_expired(&self, barrier: Option<u64>) -> Option<(RequestKind, u64)> {
        let mut best: Option<Request> = None;
        for map in [&self.read, &self.write] {
            for queue in map.values() {
                let Some(request) = queue.front() else {
                    continue;
                };
                if request.deadline > self.now
                    || !Self::eligible(request, barrier)
                    || self.blocked_by_earlier(request)
                {
                    continue;
                }
                if best.is_none_or(|current| {
                    (request.deadline, request.seq) < (current.deadline, current.seq)
                }) {
                    best = Some(*request);
                }
            }
        }
        best.map(|request| (request.kind, request.lba))
    }

    fn pick_sweep(&self, kind: RequestKind, barrier: Option<u64>) -> Option<u64> {
        let map = self.map(kind)?;
        let mut best_after: Option<u64> = None;
        let mut best_any: Option<u64> = None;
        for (&lba, queue) in map {
            let Some(request) = queue.front() else {
                continue;
            };
            if !Self::eligible(request, barrier) || self.blocked_by_earlier(request) {
                continue;
            }
            if lba >= self.cursor && best_after.is_none_or(|current| lba < current) {
                best_after = Some(lba);
            }
            if best_any.is_none_or(|current| lba < current) {
                best_any = Some(lba);
            }
        }
        best_after.or(best_any)
    }

    fn has_eligible(&self, kind: RequestKind, barrier: Option<u64>) -> bool {
        let Some(map) = self.map(kind) else {
            return false;
        };
        map.values().any(|queue| {
            queue.front().is_some_and(|request| {
                Self::eligible(request, barrier) && !self.blocked_by_earlier(request)
            })
        })
    }

    fn has_pending_before(&self, barrier: u64) -> bool {
        self.read
            .values()
            .chain(self.write.values())
            .any(|queue| queue.front().is_some_and(|request| request.seq < barrier))
    }

    fn eligible(request: &Request, barrier: Option<u64>) -> bool {
        barrier.is_none_or(|seq| request.seq < seq)
    }

    fn no_flush_between(&self, left: u64, right: u64) -> bool {
        !self
            .flushes
            .iter()
            .any(|flush| left < flush.seq && flush.seq < right)
    }

    fn blocked_by_earlier(&self, request: &Request) -> bool {
        self.read.values().chain(self.write.values()).any(|queue| {
            queue.iter().any(|other| {
                other.seq < request.seq
                    && ranges_overlap(other.lba, other.sectors, request.lba, request.sectors)
            })
        }) || self.in_flight.iter().any(|other| {
            other.seq < request.seq
                && ranges_overlap(other.lba, other.sectors, request.lba, request.sectors)
        })
    }

    fn overlaps_any(&self, request: &Request) -> bool {
        self.read.values().chain(self.write.values()).any(|queue| {
            queue
                .iter()
                .any(|other| ranges_overlap(other.lba, other.sectors, request.lba, request.sectors))
        })
    }

    fn pop_request(&mut self, kind: RequestKind, lba: u64) -> Option<Request> {
        let map = match kind {
            RequestKind::Read => &mut self.read,
            RequestKind::Write => &mut self.write,
            RequestKind::Flush => return self.flushes.pop_front(),
        };
        let queue = map.get_mut(&lba)?;
        let request = queue.pop_front()?;
        if queue.is_empty() {
            map.remove(&lba);
        }
        Some(request)
    }

    fn map(&self, kind: RequestKind) -> Option<&BTreeMap<u64, VecDeque<Request>>> {
        match kind {
            RequestKind::Read => Some(&self.read),
            RequestKind::Write => Some(&self.write),
            RequestKind::Flush => None,
        }
    }
}

fn ranges_overlap(a_lba: u64, a_sectors: u16, b_lba: u64, b_sectors: u16) -> bool {
    if a_sectors == 0 || b_sectors == 0 {
        return false;
    }
    let a_end = a_lba.saturating_add(u64::from(a_sectors));
    let b_end = b_lba.saturating_add(u64::from(b_sectors));
    a_lba < b_end && b_lba < a_end
}
