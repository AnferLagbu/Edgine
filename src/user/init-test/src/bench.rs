//! B-05 系统级块/EGFS 基准探针.
//!
//! 仅在 cpio 带 `/opt/edgine-test/share/blk-bench` 标记且带 4 MiB `/opt/edgine-test/share/bench.dat` 时运行；
//! 普通启动不触发. 所有计时在用户态用 `CLOCK_MONOTONIC` 完成, 读路径
//! 经 `pread`/`ahci_qd_wake` 真正进入内核块层.

use userlib::sys::{
    CLOCK_MONOTONIC, O_RDONLY, Timespec, ahci_qd_wake, clock_gettime, fork, fs_close, fs_open,
    fs_read, pipe_create, pread, proc_exit, wait_pid,
};
use userlib::{print, print_char, print_dec, println};

/// 触发标记；只有基准 QEMU 腿把这枚零字节文件放进 cpio.
const FLAG_PATH: &[u8] = b"/opt/edgine-test/share/blk-bench\0";
/// 基准文件 (cpio 预置, 4 MiB), 避免把 EGFS 写路径的建立成本算进读延迟.
const DATA_PATH: &[u8] = b"/opt/edgine-test/share/bench.dat\0";
/// 基准文件字节数，与 `scripts/x86_64_ahci_qd_boot_test.sh bench` 生成物一致.
const DATA_BYTES: u64 = 4 * 1024 * 1024;
/// 4 KiB 读块.
const BLOCK: usize = 4096;
/// 随机块数.
const BLOCKS: u64 = DATA_BYTES / BLOCK as u64;
/// 单线程采样上限.
const SAMPLE_CAP: usize = 512;
/// 并发 worker 上限.
const WORKERS_MAX: usize = 32;

/// 读取入口；未带标记时直接返回.
pub fn run() {
    let fd = fs_open(FLAG_PATH, O_RDONLY, 0);
    if fd < 0 {
        return;
    }
    let _ = fs_close(fd);
    if !data_present() {
        println("[BLK-BENCH] SKIP: /opt/edgine-test/share/bench.dat missing");
        return;
    }
    println("[BLK-BENCH] START");
    let mut ok = raw_qd1();
    ok &= file_seq_qd1();
    ok &= file_rand_qd1();
    ok &= file_rand_workers(8, 32);
    ok &= file_rand_workers(32, 8);
    ok &= mixed_70_30();
    if ok {
        println("[BLK-BENCH] PASS");
    } else {
        println("[BLK-BENCH] FAIL");
    }
}

/// 打开一次数据文件确认载体存在.
fn data_present() -> bool {
    let fd = fs_open(DATA_PATH, O_RDONLY, 0);
    if fd < 0 {
        return false;
    }
    let _ = fs_close(fd);
    true
}

/// 单调微秒.
fn now_us() -> Option<u64> {
    let mut ts = Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    if clock_gettime(CLOCK_MONOTONIC, &mut ts) != 0 {
        return None;
    }
    Some(
        u64::try_from(ts.tv_sec)
            .ok()?
            .saturating_mul(1_000_000)
            .saturating_add(u64::try_from(ts.tv_nsec).ok()? / 1_000),
    )
}

/// 打印无符号十进制 (探针读数上限远小于 i64).
fn dec(value: u64) {
    print_dec(i64::try_from(value).unwrap_or(i64::MAX));
}

/// 计算并打印一相: `ops` 次、`bytes` 字节、`wall_us` 微秒、样本数组.
fn report(phase: &str, ops: u64, bytes: u64, wall_us: u64, samples: &mut [u32]) {
    if ops == 0 || wall_us == 0 || samples.is_empty() {
        print("[BLK-BENCH] ");
        print(phase);
        println(" FAIL: empty samples");
        return;
    }
    samples.sort_unstable();
    let p50 = samples[samples.len().saturating_sub(1) * 50 / 100];
    let p99 = samples[samples.len().saturating_sub(1) * 99 / 100];
    print("[BLK-BENCH] phase=");
    print(phase);
    print(" ops=");
    dec(ops);
    print(" bytes=");
    dec(bytes);
    print(" wall_us=");
    dec(wall_us);
    print(" iops=");
    dec(ops.saturating_mul(1_000_000) / wall_us);
    print(" mbps=");
    dec(bytes / wall_us);
    print(" p50_us=");
    dec(u64::from(p50));
    print(" p99_us=");
    dec(u64::from(p99));
    print(" max_us=");
    dec(u64::from(samples[samples.len() - 1]));
    print_char(b'\n');
}

/// 单 worker 裸块 512 B QD1: 128 次 `ahci_qd_wake(1)`.
/// 诊断 syscall 每次只读 1 个 512 B 扇区, 故这里是 512 B 请求, 不是 4 KiB;
fn raw_qd1() -> bool {
    let mut samples = [0u32; 128];
    // 首读预热不计: 第一次 ahci_qd_wake 可能等盘/等调度窗口, 会把
    // 单次 4-5 s 的冷启动延迟藏进 wall 而 p99 看不到.
    if ahci_qd_wake(1) != 1 {
        println("[BLK-BENCH] raw-qd1 SKIP: no AHCI data disk");
        return true;
    }
    let start = now_us();
    for sample in &mut samples {
        let Some(t0) = now_us() else {
            return false;
        };
        let rc = ahci_qd_wake(1);
        let Some(t1) = now_us() else {
            return false;
        };
        if rc != 1 {
            println("[BLK-BENCH] raw-qd1 SKIP: no AHCI data disk");
            return true;
        }
        *sample = u32::try_from(t1.saturating_sub(t0)).unwrap_or(u32::MAX);
    }
    let Some(end) = now_us() else {
        return false;
    };
    report(
        "raw-512b-qd1",
        samples.len() as u64,
        samples.len() as u64 * 512,
        end.saturating_sub(start.unwrap_or(end)),
        &mut samples,
    );
    true
}

/// 单 worker EGFS 顺序 1 MiB: 256 次 4 KiB `pread`.
fn file_seq_qd1() -> bool {
    let fd = fs_open(DATA_PATH, O_RDONLY, 0);
    if fd < 0 {
        return false;
    }
    let mut samples = [0u32; SAMPLE_CAP];
    let mut buf = [0u8; BLOCK];
    let ops = 256usize;
    let start = now_us();
    for (i, sample) in samples.iter_mut().take(ops).enumerate() {
        let Some(t0) = now_us() else {
            let _ = fs_close(fd);
            return false;
        };
        let n = pread(fd, &mut buf, i64::try_from(i * BLOCK).unwrap_or(i64::MAX));
        let Some(t1) = now_us() else {
            let _ = fs_close(fd);
            return false;
        };
        if n != i32::try_from(BLOCK).unwrap_or(i32::MAX) {
            println("[BLK-BENCH] seq read short");
            let _ = fs_close(fd);
            return false;
        }
        *sample = u32::try_from(t1.saturating_sub(t0)).unwrap_or(u32::MAX);
    }
    let _ = fs_close(fd);
    let Some(end) = now_us() else {
        return false;
    };
    report(
        "egfs-seq1m-qd1",
        u64::try_from(ops).unwrap_or(u64::MAX),
        u64::try_from(ops * BLOCK).unwrap_or(u64::MAX),
        end.saturating_sub(start.unwrap_or(end)),
        &mut samples[..ops],
    );
    true
}

/// 单 worker EGFS 随机 4 KiB QD1: 256 次 `pread`, LCG 选块.
fn file_rand_qd1() -> bool {
    let fd = fs_open(DATA_PATH, O_RDONLY, 0);
    if fd < 0 {
        return false;
    }
    let mut samples = [0u32; SAMPLE_CAP];
    let mut buf = [0u8; BLOCK];
    let ops = 256usize;
    let mut seed = 0x1234_5678_9abc_def0u64;
    let start = now_us();
    for sample in samples.iter_mut().take(ops) {
        seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        let offset = (seed % BLOCKS) * BLOCK as u64;
        let Some(t0) = now_us() else {
            let _ = fs_close(fd);
            return false;
        };
        let n = pread(fd, &mut buf, i64::try_from(offset).unwrap_or(i64::MAX));
        let Some(t1) = now_us() else {
            let _ = fs_close(fd);
            return false;
        };
        if n != i32::try_from(BLOCK).unwrap_or(i32::MAX) {
            println("[BLK-BENCH] rand read short");
            let _ = fs_close(fd);
            return false;
        }
        *sample = u32::try_from(t1.saturating_sub(t0)).unwrap_or(u32::MAX);
    }
    let _ = fs_close(fd);
    let Some(end) = now_us() else {
        return false;
    };
    report(
        "egfs-rand4k-qd1",
        u64::try_from(ops).unwrap_or(u64::MAX),
        u64::try_from(ops * BLOCK).unwrap_or(u64::MAX),
        end.saturating_sub(start.unwrap_or(end)),
        &mut samples[..ops],
    );
    true
}

/// 70/30 混合访问: 单 worker 100 次 4 KiB 读, 70 次顺序读 `/opt/edgine-test/share/bench.dat`,
/// 30 次随机读. EGFS 写路径对同一对象重复 4 KiB 写会在第三次左右短写
/// (每次 syscall 被拆成 16 个 256 B COW 对象写), 本相不把该已知限制
/// 混进读数; 写路径能力与限制在报告中单列.
fn mixed_70_30() -> bool {
    let rfd = fs_open(DATA_PATH, O_RDONLY, 0);
    if rfd < 0 {
        println("[BLK-BENCH] mix open-read failed");
        return false;
    }
    let mut samples = [0u32; 100];
    let mut rbuf = [0u8; BLOCK];
    let mut seed = 0x0f0e_0d0c_0b0a_0908u64;
    let mut sequential = 0u64;
    let start = now_us();
    for (i, sample) in samples.iter_mut().enumerate() {
        let Some(t0) = now_us() else {
            let _ = fs_close(rfd);
            return false;
        };
        let offset = if i % 10 < 7 {
            let off = (sequential * BLOCK as u64) % DATA_BYTES;
            sequential += 1;
            off
        } else {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            (seed % BLOCKS) * BLOCK as u64
        };
        let rc = pread(rfd, &mut rbuf, i64::try_from(offset).unwrap_or(i64::MAX));
        let Some(t1) = now_us() else {
            let _ = fs_close(rfd);
            return false;
        };
        if rc != i32::try_from(BLOCK).unwrap_or(i32::MAX) {
            println("[BLK-BENCH] mix read short");
            let _ = fs_close(rfd);
            return false;
        }
        *sample = u32::try_from(t1.saturating_sub(t0)).unwrap_or(u32::MAX);
    }
    let _ = fs_close(rfd);
    let Some(end) = now_us() else {
        return false;
    };
    report(
        "egfs-mix70-30-qd1",
        u64::try_from(samples.len()).unwrap_or(u64::MAX),
        u64::try_from(samples.len() * BLOCK).unwrap_or(u64::MAX),
        end.saturating_sub(start.unwrap_or(end)),
        &mut samples,
    );
    true
}

/// 子进程主体: 等起跑门, 执行 `ops` 次随机 4 KiB 读, 把延迟数组写回结果管道.
fn worker_child(worker: usize, ops: usize, gate: [i32; 2], result: [i32; 2]) -> ! {
    let _ = fs_close(gate[1]);
    let _ = fs_close(result[0]);
    let mut token = [0u8; 1];
    let _ = fs_read(gate[0], &mut token);
    let fd = fs_open(DATA_PATH, O_RDONLY, 0);
    if fd < 0 {
        proc_exit(1);
    }
    let mut buf = [0u8; BLOCK];
    let mut local = [0u32; WORKERS_MAX];
    let mut seed = 0x9e37_79b9_7f4a_7c15u64 ^ (worker as u64).wrapping_mul(0x1000);
    for slot in local.iter_mut().take(ops) {
        seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        let offset = (seed % BLOCKS) * BLOCK as u64;
        let Some(t0) = now_us() else {
            proc_exit(2);
        };
        let n = pread(fd, &mut buf, i64::try_from(offset).unwrap_or(i64::MAX));
        let Some(t1) = now_us() else {
            proc_exit(2);
        };
        if n != i32::try_from(BLOCK).unwrap_or(i32::MAX) {
            proc_exit(3);
        }
        *slot = u32::try_from(t1.saturating_sub(t0)).unwrap_or(u32::MAX);
    }
    let _ = fs_close(fd);
    // SAFETY: local 是本进程栈上 [u32; 32], ops <= 32; 按字节只读切片不越界,
    // fork 后子进程独占自己的栈, 写回前地址有效.
    let bytes = unsafe {
        core::slice::from_raw_parts(
            local.as_ptr().cast::<u8>(),
            ops * core::mem::size_of::<u32>(),
        )
    };
    let _ = userlib::sys::fs_write(result[1], bytes);
    let _ = fs_close(result[1]);
    proc_exit(0);
}

/// 多 worker 随机 4 KiB 文件读; 起跑门与结果都走 pipe, 不共享匿名页.
/// 每个 worker 结束时把本槽延迟数组一次写入结果管道, 父进程按字节流读取.
fn file_rand_workers(workers: usize, ops: usize) -> bool {
    if workers == 0
        || workers > WORKERS_MAX
        || ops == 0
        || ops > WORKERS_MAX
        || workers * ops > 4096
    {
        return false;
    }
    let mut gate = [-1i32; 2];
    let mut result = [-1i32; 2];
    if pipe_create(&mut gate) != 0 || pipe_create(&mut result) != 0 {
        let _ = fs_close(gate[0]);
        let _ = fs_close(gate[1]);
        let _ = fs_close(result[0]);
        let _ = fs_close(result[1]);
        return false;
    }
    let mut pids = [0i32; WORKERS_MAX];
    for (worker, slot) in pids.iter_mut().take(workers).enumerate() {
        let pid = fork();
        if pid == 0 {
            worker_child(worker, ops, gate, result);
        }
        if pid > u64::from(i32::MAX as u32) {
            let _ = fs_close(gate[0]);
            let _ = fs_close(gate[1]);
            let _ = fs_close(result[0]);
            let _ = fs_close(result[1]);
            return false;
        }
        *slot = i32::try_from(pid).unwrap_or(i32::MAX);
    }
    let _ = fs_close(gate[0]);
    let _ = fs_close(result[1]);
    let start = now_us();
    let tokens = [1u8; WORKERS_MAX];
    let _ = userlib::sys::fs_write(gate[1], &tokens[..workers]);
    let _ = fs_close(gate[1]);
    let need = workers * ops;
    let mut samples = [0u32; WORKERS_MAX * WORKERS_MAX];
    let mut got = 0usize;
    let byte_len = need * core::mem::size_of::<u32>();
    // SAFETY: samples 是父进程栈上 [u32; 32*32], workers*ops <= 4096 个样本,
    // byte_len 与样本数一致; raw 只在本函数内存活, 不与子进程共享.
    let raw =
        unsafe { core::slice::from_raw_parts_mut(samples.as_mut_ptr().cast::<u8>(), byte_len) };
    while got < byte_len {
        let n = fs_read(result[0], &mut raw[got..]);
        if n <= 0 {
            break;
        }
        got += usize::try_from(n).unwrap_or(0);
    }
    let _ = fs_close(result[0]);
    let ok = got == byte_len;
    print("[BLK-BENCH] workers=");
    dec(workers as u64);
    print(" got=");
    dec(got as u64);
    print("/");
    dec(byte_len as u64);
    print_char(b'\n');
    for pid in pids.iter().take(workers) {
        let _ = wait_pid(*pid);
    }
    let Some(end) = now_us() else {
        return false;
    };
    report(
        if workers == 8 {
            "egfs-rand4k-qd8"
        } else {
            "egfs-rand4k-qd32"
        },
        need as u64,
        (need * BLOCK) as u64,
        end.saturating_sub(start.unwrap_or(end)),
        &mut samples[..need],
    );
    ok
}
