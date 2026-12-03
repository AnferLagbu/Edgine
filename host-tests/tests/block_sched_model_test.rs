// SPDX-License-Identifier: MPL-2.0
//! B-00 块层 I/O 调度参考模型对拍.
//!
//! 追踪：`docs/plan/block-scheduling-engineering.md` B-00.
//!
//! 验收点：
//! - `none` 按提交顺序；连续 LBA 合并；
//! - 同 LBA 的读不能越过先到的写；
//! - `deadline` 到期请求插队，正常路径按 C-LOOK 方向；
//! - `Flush` 是全屏障，屏障前请求完成前不发 flush，flush 完成前不放行后续请求；
//! - 读批次与写饥饿守卫生效；
//! - 队列深度/合并上限/非法参数/未知完成等非 happy path 可证伪；
//! - 随机序列下请求不丢失、不重复、FIFO 顺序不被破坏。

use edgine_host_tests::block_sched_model::{Config, Model, ModelError, Policy, RequestKind};

fn config(policy: Policy) -> Config {
    Config {
        policy,
        ..Config::default()
    }
}

#[test]
fn none_is_fifo_and_merges_contiguous_requests() {
    let mut model = Model::new(Config {
        policy: Policy::None,
        max_merge_sectors: 8,
        ..Config::default()
    });
    let first = model.submit(RequestKind::Read, 10, 1).unwrap();
    let merged = model.submit(RequestKind::Read, 11, 1).unwrap();
    let later = model.submit(RequestKind::Read, 20, 1).unwrap();

    assert_eq!(first, merged, "连续读必须合并到同一个请求 id");
    assert_eq!(model.stats().merged, 1);

    let request = model.dispatch().unwrap();
    assert_eq!(request.id, first);
    assert_eq!((request.lba, request.sectors), (10, 2));
    model.complete(request.id).unwrap();

    let request = model.dispatch().unwrap();
    assert_eq!(request.id, later);
    assert_eq!(request.lba, 20);
}

#[test]
fn same_lba_read_waits_for_earlier_write() {
    let mut model = Model::new(config(Policy::Deadline));
    let write = model.submit(RequestKind::Write, 5, 1).unwrap();
    let read = model.submit(RequestKind::Read, 5, 1).unwrap();

    let first = model.dispatch().unwrap();
    assert_eq!(first.id, write, "同 LBA 的读不能越过先到的写");
    model.complete(first.id).unwrap();

    let second = model.dispatch().unwrap();
    assert_eq!(second.id, read);
}

#[test]
fn deadline_expired_request_jumps_ahead_of_lba_sweep() {
    let mut model = Model::new(Config {
        policy: Policy::Deadline,
        read_deadline_ticks: 10,
        ..Config::default()
    });
    let far = model.submit(RequestKind::Read, 100, 1).unwrap();
    model.tick(11);
    let near = model.submit(RequestKind::Read, 0, 1).unwrap();

    let first = model.dispatch().unwrap();
    assert_eq!(first.id, far, "已到期请求必须优先于 C-LOOK 起点");
    model.complete(first.id).unwrap();

    let second = model.dispatch().unwrap();
    assert_eq!(second.id, near);
}

#[test]
fn flush_is_a_full_barrier() {
    let mut model = Model::new(Config {
        policy: Policy::None,
        max_in_flight: 2,
        ..Config::default()
    });
    let write_before = model.submit(RequestKind::Write, 0, 1).unwrap();
    let flush = model.submit_flush().unwrap();
    let write_after = model.submit(RequestKind::Write, 100, 1).unwrap();

    let first = model.dispatch().unwrap();
    assert_eq!(first.id, write_before);
    assert!(model.dispatch().is_none(), "屏障前写未完成前不能发 flush");
    model.complete(write_before).unwrap();

    let barrier = model.dispatch().unwrap();
    assert_eq!(barrier.id, flush);
    assert!(model.dispatch().is_none(), "flush 在飞时不能放行屏障后的写");
    model.complete(flush).unwrap();

    let last = model.dispatch().unwrap();
    assert_eq!(last.id, write_after);
}

#[test]
fn flush_prevents_merging_across_barrier() {
    let mut model = Model::new(Config {
        policy: Policy::None,
        max_merge_sectors: 8,
        ..Config::default()
    });
    let before = model.submit(RequestKind::Write, 0, 1).unwrap();
    let flush = model.submit_flush().unwrap();
    let after = model.submit(RequestKind::Write, 1, 1).unwrap();

    assert_ne!(before, after, "屏障两侧的连续写不得合并");
    let first = model.dispatch().unwrap();
    assert_eq!(first.id, before);
    model.complete(first.id).unwrap();
    let barrier = model.dispatch().unwrap();
    assert_eq!(barrier.id, flush);
    model.complete(flush).unwrap();
    let last = model.dispatch().unwrap();
    assert_eq!(last.id, after);
}

#[test]
fn merge_does_not_cross_a_second_flush() {
    let mut model = Model::new(Config {
        policy: Policy::None,
        max_merge_sectors: 8,
        ..Config::default()
    });
    let first_write = model.submit(RequestKind::Write, 0, 1).unwrap();
    let first_flush = model.submit_flush().unwrap();
    let second_write = model.submit(RequestKind::Write, 1, 1).unwrap();
    let second_flush = model.submit_flush().unwrap();
    let third_write = model.submit(RequestKind::Write, 2, 1).unwrap();

    assert_ne!(first_write, second_write);
    assert_ne!(second_write, third_write);

    let request = model.dispatch().unwrap();
    assert_eq!(request.id, first_write);
    model.complete(first_write).unwrap();
    let request = model.dispatch().unwrap();
    assert_eq!(request.id, first_flush);
    model.complete(first_flush).unwrap();
    let request = model.dispatch().unwrap();
    assert_eq!(request.id, second_write);
    model.complete(second_write).unwrap();
    let request = model.dispatch().unwrap();
    assert_eq!(request.id, second_flush);
    model.complete(second_flush).unwrap();
    let request = model.dispatch().unwrap();
    assert_eq!(request.id, third_write);
}

#[test]
fn read_batch_limit_forces_pending_write() {
    let mut model = Model::new(Config {
        policy: Policy::Deadline,
        read_batch_limit: 2,
        write_starve_limit: 2,
        max_merge_sectors: 1,
        max_in_flight: 8,
        ..Config::default()
    });
    let write = model.submit(RequestKind::Write, 1_000, 1).unwrap();
    for lba in 0..6 {
        model.submit(RequestKind::Read, lba, 1).unwrap();
    }

    let mut dispatched = Vec::new();
    for _ in 0..3 {
        let request = model.dispatch().unwrap();
        dispatched.push(request.id);
        model.complete(request.id).unwrap();
    }

    assert!(
        dispatched.contains(&write),
        "连续读达到批次上限后必须放行写，实际派发: {dispatched:?}"
    );
}

#[test]
fn in_flight_limit_blocks_dispatch_until_complete() {
    let mut model = Model::new(Config {
        policy: Policy::None,
        max_in_flight: 1,
        max_merge_sectors: 1,
        ..Config::default()
    });
    let first = model.submit(RequestKind::Read, 0, 1).unwrap();
    let second = model.submit(RequestKind::Read, 1, 1).unwrap();

    let request = model.dispatch().unwrap();
    assert_eq!(request.id, first);
    assert!(model.dispatch().is_none(), "QD1 时第二个请求不能派发");
    model.complete(first).unwrap();

    let request = model.dispatch().unwrap();
    assert_eq!(request.id, second);
}

#[test]
fn merge_respects_max_merge_sectors() {
    let mut model = Model::new(Config {
        policy: Policy::None,
        max_merge_sectors: 2,
        ..Config::default()
    });
    let first = model.submit(RequestKind::Read, 0, 1).unwrap();
    let second = model.submit(RequestKind::Read, 1, 1).unwrap();
    let third = model.submit(RequestKind::Read, 2, 1).unwrap();

    assert_eq!(first, second);
    assert_ne!(first, third, "超过合并上限后必须新开请求");

    let request = model.dispatch().unwrap();
    assert_eq!(request.sectors, 2);
    model.complete(request.id).unwrap();
    let request = model.dispatch().unwrap();
    assert_eq!(request.id, third);
    assert_eq!(request.sectors, 1);
}

#[test]
fn invalid_arguments_and_unknown_completion_are_rejected() {
    let mut model = Model::new(config(Policy::None));
    assert_eq!(
        model.submit(RequestKind::Read, 0, 0),
        Err(ModelError::InvalidSectors)
    );
    assert_eq!(
        model.submit(RequestKind::Read, u64::MAX, 1),
        Err(ModelError::InvalidLba)
    );
    assert_eq!(model.complete(999), Err(ModelError::UnknownRequest));

    let mut full = Model::new(Config {
        policy: Policy::None,
        max_queue_depth: 1,
        ..Config::default()
    });
    full.submit(RequestKind::Read, 0, 1).unwrap();
    assert_eq!(
        full.submit(RequestKind::Read, 10, 1),
        Err(ModelError::QueueFull)
    );
}

#[test]
fn remove_fails_pending_and_in_flight_requests() {
    let mut model = Model::new(Config {
        policy: Policy::None,
        max_in_flight: 2,
        max_merge_sectors: 1,
        ..Config::default()
    });
    let first = model.submit(RequestKind::Read, 0, 1).unwrap();
    model.submit(RequestKind::Read, 10, 1).unwrap();
    let in_flight = model.dispatch().unwrap();
    assert_eq!(in_flight.id, first);

    assert_eq!(model.remove(), 2, "在飞 1 个 + 排队 1 个必须全部失败");
    assert!(model.is_removed());
    assert_eq!(model.pending_len(), 0);
    assert_eq!(model.in_flight_len(), 0);
    assert_eq!(
        model.submit(RequestKind::Read, 20, 1),
        Err(ModelError::DeviceRemoved)
    );
    assert_eq!(model.submit_flush(), Err(ModelError::DeviceRemoved));
    assert!(model.dispatch().is_none());
    assert_eq!(model.complete(first), Err(ModelError::UnknownRequest));
    assert_eq!(model.remove(), 0);
}

#[test]
fn randomized_fifo_does_not_lose_or_duplicate_requests() {
    let mut model = Model::new(Config {
        policy: Policy::None,
        max_merge_sectors: 1,
        max_queue_depth: 512,
        max_in_flight: 1,
        ..Config::default()
    });
    let mut state = 0x5eed_1234_9876_abcd_u64;
    let mut submitted = Vec::new();
    for _ in 0..200 {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        let lba = state % 32;
        let kind = if state & 1 == 0 {
            RequestKind::Read
        } else {
            RequestKind::Write
        };
        submitted.push(model.submit(kind, lba, 1).unwrap());
    }

    let mut completed = Vec::new();
    while model.pending_len() > 0 {
        let request = model.dispatch().unwrap();
        completed.push(request.id);
        model.complete(request.id).unwrap();
    }

    assert_eq!(completed, submitted, "none 策略必须保持提交顺序");
    assert_eq!(model.in_flight_len(), 0);
}
