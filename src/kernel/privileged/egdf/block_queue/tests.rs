use super::queue::BlockQueue;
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
