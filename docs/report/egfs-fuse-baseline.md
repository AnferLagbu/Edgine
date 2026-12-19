# EGFS FUSE 性能基线

## 环境与命令

- 主机：Linux 7.3.8-300.fc45.x86_64，AMD Ryzen 5 5500U。
- 构建：release（`cargo build --manifest-path host-tests/Cargo.toml --release --bin egfs-fuse --target-dir other/target`）。
- 命令：`other/target/release/egfs-fuse bench /tmp/egfs_fuse_bench.img 16`。
- 镜像几何：输入 16 MiB 负载，自动创建 40 MiB 镜像（`payload_mb * 2 + 8`）；顺序写每 4 MiB 主动提交一次，以适配默认 8 MiB 脏数据预算。

## 读数

层标记均为 `core`（核心 + 文件块后端，不含 FUSE 内核往返与适配器锁开销）。

| 指标 | 数值 | 说明 |
|---|---:|---|
| `sequential_write_mb_s` | 112 MiB/s | 含每 4 MiB 同步提交 |
| `sequential_read_mb_s` | 352 MiB/s | 4096 字节块循环读 |
| `random_read_4k_ops_s` | 94527 ops/s | 1000 次随机 4K 寻道读 |
| `metadata_create_ops_s` | 432935 ops/s | 200 次创建文件后一次同步 |
| `snapshot_create_ms` | 0 ms | 毫秒取整，低于 1 ms |

## 口径说明

- 本基线只作为第一波可移植性验证的记录值，不作为性能门槛。
- 顺序写包含周期同步提交，数值不能直接与无同步顺序写对比；随机读与元数据操作在单线程下测得。
- FUSE 适配器当前单线程、无 writeback 缓存，性能阶段若引入内核模块或多线程适配器需重录基线。
