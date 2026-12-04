# 块层与 EGFS 系统级基准（B-05）

> `spa.read_bp` 已把块 I/O 移出 vdev 锁，4 KiB 读由一次多扇区请求完成；QEMU 单启基准六相全部 PASS。但 EGFS 单 BP 对象无法持久化 4 MiB 文件，QD32 只比 QD1 高 1.27 倍，不能声明线性扩展，也不能把首启热读数字当成冷盘 IOPS。

## 结论

- **锁外化已成立**：host 测试用两块共享并发计数的 `SlowDisk` 同时调用 `read_bp`，观测到 `max_active == 2`，且每盘 `blk_read_multi` 只调用一次，证明 vdev 锁没有跨 I/O 持有，4 KiB 读没有退化成 8 次单扇区请求。
- **系统级基准可重复**：`scripts/x86_64_ahci_qd_boot_test.sh bench` 在全新 128 MiB AHCI 盘上首启运行用户态探针，六相输出完整并以 `[BLK-BENCH] PASS` 结束；本次证据固化为 `other/build/log/block_system_bench_run26.log`。
- **QD32 未扩展**：EGFS 随机 4 KiB QD1 为 2,415 IOPS，QD8 升到 3,200 IOPS（1.33 倍），QD32 反降到 2,169 IOPS。`read_bp_range` 仍是“一次调用同步等待一个区间”，没有把同一文件的多个块请求批量提交，因此锁外化只释放了跨进程串行，未形成深队列。
- **4 MiB 文件不可持久化**：EGFS 对象只有一个 `obj.bp`，写路径每次 256 B 都 COW 替换整个对象且不释放旧 BP；cpio 安装的 4 MiB `/bench.dat` 在二启只能读回最后一次写留下的块。基准腿因此只跑首启，不把该限制伪装成 remount 读数。
- **未验真盘**：全部数字来自 QEMU TCG + AHCI 模拟盘，没有 SATA HDD/SSD、NVMe 真机读数。

## 实现

### `read_bp` 锁外 I/O

`src/kernel/functions/fs/egfs/spa.rs` 的 `read_bp` 在 vdev 锁内只克隆目标 `EgfsVdevConfig`，释放锁后调用 `read_dva` 完成块读，成功后用短锁更新读计数。`read_dva` 按 DVA 的 `offset + asize` 计算覆盖扇区，对齐且长度为 512 整数倍时直接读入调用方缓冲，否则先读覆盖扇区再切片。

`read_bp_range` 在同一锁外路径上增加对象内区间语义：压缩/加密块返回 `KernelError::NotSupported`，逐 DVA 检查 `offset + len <= dva.asize`，缺失 vdev 返回 `KernelError::NoDevice`。它让 `egfs_data.read` 的 4 KiB 读只取覆盖扇区，而不是整块重读。

### 多扇区与 4 KiB 文件读

`src/kernel/functions/fs/egfs/vdev.rs` 删除逐 512 B 调用 `hdd_read_sector` 的 `read_sectors`，新增 `read_sectors_with_config`：一次 `egdf_blk_read_sectors` 读 `count` 个扇区，并加 `partition_start`。`write_sectors` 同样改为一次 `egdf_blk_write_sectors`，但 `spa.write_bp` 仍在 vdev 锁内等待写 I/O，本项没有改异步写。

`src/kernel/functions/fs/egfs/egfs_data.rs` 的 `read` 改为按 `HV_POOL_BLOCK_SIZE`（4096）循环：每轮算对象内块偏移与块内偏移，构造 `EgfsArcKey`；ARC 命中直接复制，未命中且为磁盘模式时用 `read_bp_range` 读 `min(4K, obj.size - block_offset, bp.physical_size)`，成功插入 ARC，失败保持零填充。一次 `read` 可跨多个 4 KiB 块，不再只返回一个块。

### 用户态探针

`src/user/init/src/bench.rs` 由 `/bin/blk-bench` 标记触发，要求 `/bench.dat` 存在；普通启动不运行。各相用 `CLOCK_MONOTONIC` 在用户态计时，输出 `wall_us`、IOPS、MB/s、p50/p99/max。多 worker 相用起跑门 pipe 和结果 pipe，不共享匿名页；每个 worker 用栈上 4 KiB 缓冲 `pread`，结束后一次性把本槽延迟写回父进程。

`scripts/make_initramfs_cpio.py` 只在标记与数据文件都存在时把 `bench.dat` 和 `bin/blk-bench` 装进 cpio；`scripts/x86_64_ahci_qd_boot_test.sh` 的 `bench` 模式创建零字节标记、4 MiB 零文件、重打 cpio，运行首启后校验六相并 `exit 0`，不做二启。

## 基准环境与口径

| 项 | 值 |
|---|---|
| 宿主 CPU | AMD Ryzen 5 5500U，12 线程 |
| 虚拟化 | QEMU 11.1.3，TCG（无 KVM） |
| 客户机 | q35，2 vCPU，512 MiB 内存 |
| 磁盘 | `ide-hd`，AHCI，128 MiB raw 镜像，全新零盘后首启格式化 |
| 文件系统 | EGFS，挂载 `/disk`，4 KiB 池块 |
| 基准文件 | cpio 预置 `/bench.dat`，4 MiB |
| 启动次数 | 仅首启；二启不纳入 B-05 读数 |

口径说明：

- **裸块相**：`raw-512b-qd1` 调 `ahci_qd_wake(1)`，诊断 syscall 每次只读盘尾 1 个 512 B 扇区，单进程串行 128 次。它是裸设备单请求基线，**不是 4 KiB 裸读**；没有裸块 QD32 或顺序 1 MiB 读数。
- **EGFS 顺序相**：`egfs-seq1m-qd1` 单进程 256 次 4 KiB `pread`，顺序覆盖 1 MiB。
- **EGFS 随机相**：`egfs-rand4k-qd1` / `qd8` / `qd32` 分别 1 / 8 / 32 个进程，随机 4 KiB 文件读；QD8 为 8×32 次，QD32 为 32×8 次，总请求均为 256。
- **混合相**：`egfs-mix70-30-qd1` 单进程 100 次 4 KiB 读，70% 顺序 + 30% 随机；**只读，不含写**。
- **缓存**：首启 cpio 安装后未做 cache drop，EGFS 读可能命中 ARC 或同启动块缓存；表中数字是热读上限，不是冷盘 IOPS。
- **计时**：用户态墙钟含 syscall、调度与块 I/O；p50/p99 为单请求延迟样本排序，max 暴露宿主抖动。

## 结果

本次 PASS 运行（`other/build/log/block_system_bench_run26.log`）：

| 相 | 请求 | 并发 | 请求数 | wall (ms) | IOPS | MB/s | p50 (ms) | p99 (ms) | max (ms) |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `raw-512b-qd1` | 512 B | 1 | 128 | 352 | 363 | 0.19 | 3 | 4 | 4 |
| `egfs-seq1m-qd1` | 4 KiB 顺序 | 1 | 256 | 276 | 927 | 3.6 | 1 | 2 | 2 |
| `egfs-rand4k-qd1` | 4 KiB 随机 | 1 | 256 | 106 | 2,415 | 9.4 | 0 | 1 | 1 |
| `egfs-rand4k-qd8` | 4 KiB 随机 | 8 | 256 | 80 | 3,200 | 12.5 | 0 | 14 | 29 |
| `egfs-rand4k-qd32` | 4 KiB 随机 | 32 | 256 | 118 | 2,169 | 8.5 | 0 | 22 | 42 |
| `egfs-mix70-30-qd1` | 4 KiB 70/30 读 | 1 | 100 | 39 | 2,564 | 10.0 | 0 | 1 | 1 |

同配置另一次 PASS 运行（`/tmp/bench_run20.log`）的波动范围：raw 343–366 IOPS，seq 911 IOPS，随机 QD1 2,370–2,438 IOPS，QD8 2,909–3,324 IOPS，QD32 2,752–3,084 IOPS，混合 2,040–2,777 IOPS。QD32 在不同运行间可差约 12%，宿主 TCG 抢占与 AHCI 模拟延迟不可忽略。

## 分析

- **裸块 512 B QD1 只有 366 IOPS**，单次约 2.7 ms，说明该诊断路径每次 syscall 都在同步等一个扇区完成。它适合证明块层能读，不适合作为 4 KiB 裸设备性能上限。
- **EGFS 随机 4 KiB QD1 的 2,438 IOPS 高于裸块 512 B**，不是文件系统比裸设备快，而是首启热缓存/ARC 命中占主导；两条口径不可直接横比。
- **QD8 相对 QD1 仅 1.19 倍，QD32 仅 1.27 倍**。host 测试已排除 vdev 锁跨 I/O，剩余瓶颈是 `read_bp_range` 每次同步等待一个区间、单文件单 BP 无法形成多块并行，以及 QEMU TCG 双 vCPU 的块完成中断开销。QD8/QD32 的 p99 从 1 ms 升到 17/11 ms、max 到 41/25 ms，说明并发主要把延迟堆到尾部，没有转成吞吐。
- **顺序 1 MiB 只有 3.6 MB/s、927 IOPS**，每次 4 KiB 读约 1.1 ms；顺序读没有比随机读更快，进一步说明热缓存与固定 syscall/块层开销占主导，而不是盘面寻道。

## 限制

- **EGFS 单 BP 对象不能持久化 4 MiB 文件**：`egfs_data.write` 每个 256 B 都 `cow_bp` 替换整个对象，旧 BP 不释放；cpio 安装后的 `/bench.dat` 实际只保留最后一次写的数据。首启读依赖同启动内块内容/ARC，二启会短读或失败。因此本报告只声明首启读数，不声明 remount 文件读性能。
- **写路径未纳入**：4 KiB `write` 被 `write_syscall` 拆成 16 次 256 B `vfs_write_kernel`，每次 COW 整个对象；尝试 4 KiB 追加、覆盖、30 个独立文件各写一次，均在第三次左右短写。70/30 相因此改为只读 70/30，写能力与短写限制单列，不混入吞吐数字。
- **QD32 未达块层深队列**：有 QD32 的文件读读数，但它不是 32 个块请求同时在途的线性扩展证据；不能用于声明 AHCI NCQ 或块队列已达到 QD32 吞吐。
- **无 CPU%**：目标内核 `getrusage(RUSAGE_CHILDREN)` 未实现子进程统计，用户态探针无法取得可信 CPU 时间；QEMU 宿主 CPU 抢占也无法归属到客户机相，故不输出 CPU%。
- **未验真盘**：没有 SATA HDD、SATA SSD、NVMe 真机；QEMU 模拟盘不覆盖真实寻道、写缓存、NCQ 深度与错误时序。
- **宿主抖动**：多次运行出现单次 4–5 s 延迟，raw/seq 的 max 偶发到秒级；本次运行 max 已收敛到 42 ms 以内，但 QD32 仍需按区间而非单点解读。

## 复现

```bash
cd /home/anfer/Projects/Edgine
# 在包含本报告的 B-05 提交上
scripts/x86_64_ahci_qd_boot_test.sh bench
```

脚本会构建 `KERNEL_FEATURES=ahci-wake` 的 x86_64 镜像，创建 4 MiB `bench.dat` 与零字节 `blk-bench.flag`，重打 cpio，启动全新 128 MiB AHCI 盘并断言六相。证据日志：`other/build/log/block_system_bench_run26.log`。host 侧锁外化与区间读：

```bash
cd host-tests
cargo test --test egfs_disk_persist_test
```

期望 `11 passed; 0 failed`，其中 `read_bp_runs_io_outside_vdev_lock_and_uses_multi_sector` 与 `read_bp_range_reads_only_covered_sectors` 直接覆盖 B-05 改动。

## 验收映射

| 计划要求 | 证据 | 判定 |
|---|---|---|
| `spa.read_bp` 同步块 I/O 移出 vdev 锁 | host 并发测试 `max_active == 2`；`read_dva` 锁外读 | 达成 |
| 复用块层批量等待，不逐扇区 | `read_sectors_with_config` 一次多扇区；host `multi_calls == 1` | 达成 |
| 顺序 1 MiB QD1 | `egfs-seq1m-qd1` 927 IOPS / 3.6 MB/s | 有读数（热缓存） |
| 随机 4K QD1/QD32 | QD1 2,415 IOPS；QD8 3,200 IOPS；QD32 2,169 IOPS | 有读数，QD8 后不再扩展 |
| 70/30 混合 | `egfs-mix70-30-qd1` 只读 70/30 | 部分达成，写未纳入 |
| 1–8 线程 | QD1/QD8；QD32 另列 | 达成 |
| 硬件、队列、请求大小、裸设备/文件系统口径 | 本文环境与口径节 | 达成 |
| 至少一组 EGFS QD1/QD32 | 上表 | 达成 |
| 无真机写“未验真盘” | 限制节 | 达成 |
| QD32 未达写上限与瓶颈 | 分析节 | 达成 |
