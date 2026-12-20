# EGFS 真实 USB 块设备验收报告

## 对象与环境

- 验证主机：BIXI Linux，用户态 release 二进制由 `host-tests` 构建。
- 目标设备：`/dev/disk/by-id/usb-Netac_OnlyDisk_3085474631620003-0:0`（整盘 `/dev/sda`）。
- 设备属性：Netac OnlyDisk，序列号 `3085474631620003`，容量 `29700 MiB` / `60825600` 扇区，逻辑/物理扇区均为 512 字节，USB 可移动盘。
- 操作权限：设备节点属 `root:disk`，raw 操作与 FUSE 挂载以 root 执行。

## 实现范围

- 新增 Linux 专用 raw 块设备后端 `host-tests/src/egfs_raw_block.rs`：`RawBlockDevice` 实现 `EgfsBlockDevice` 并以 512 字节扇区读写整盘；`open_data_device` 自动区分普通文件与块设备。
- 新增 `host-tests/src/bin/egfs_mkfs.rs` 与 `tools/egfs-mkfs`：必须显式 `--force`，只接受 `/dev/disk/by-id/usb-*` 整盘，校验 sysfs USB 传输、序列号、容量与逻辑扇区，拒绝根盘、分区、已挂载整盘或任一分区；格式化后要求 v2 特性位并同步落盘。
- `egfs-fuse`、`egfs-fsck`、`egfs-scrub` 均可直接读取块设备；`egfs-fsck --repair` 拒绝块设备（退出码 2），避免对块设备执行文件复制。
- 手工验收脚本：`scripts/egfs_usb_acceptance.sh`、`scripts/egfs_usb_replug_verify.sh`、`scripts/egfs_usb_drop_test.sh`。

## 验收结果

| 阶段 | 动作与负载 | 结果 |
|---|---|---|
| 格式化 | `egfs-mkfs --device ... --force --expect-serial 3085474631620003 --expect-size-mib 29700` | `formatted: ... (v2, 29700 MiB, 60825600 sectors, logical=512 physical=512, serial=3085474631620003)` |
| 混合负载 | 多级目录、`small.txt`、8 MiB 随机 `large.bin`、64 MiB 稀疏 `sparse.bin`（HEAD/TAIL）、`user.egfs=usb-ok` xattr、快照 `usb-snap1`、`after-snap.txt` | 全部写入成功；`large.bin` sha256=`85899a1d8d75001723125aaca78ce3857961ba322a6e859b05552ffc970c0789`；快照创建 `ok 1` |
| 卸载重挂 | 重新挂载同一 U 盘，校验文件 hash、稀疏文件首尾、xattr 与快照 | 全部一致；`usb-snap1` 仍存在 |
| 卸载后校验 | `egfs-fsck`、`egfs-scrub` | `uberblock/metadata/references/zil` 全部 ok；`scrub: verified=2124 corrupt=0`；`result: clean` |
| 物理重插 | 拔下 U 盘后重新插入，执行 `egfs_usb_replug_verify.sh` | 仍映射为 `/dev/sda`；hash、稀疏文件、xattr、`usb-snap1` 保留；fsck/scrub `clean`；`REPLUG_VERIFY_OK` |
| 写入中拔盘 | 持续写入 8 MiB `drop.bin`，提示后物理拔盘；写入报 I/O 错误并懒卸载；插回后校验 | `WRITER_EXIT_CODE=7`、`UNPLUG_DETECTED=OK`；重插后 fsck/scrub `clean`；原有数据、稀疏文件、xattr、`usb-snap1` 完整；未提交 `drop.bin` 残留 0 字节；`DROP_TEST_OK` |

## 物理验收暴露并修复的缺陷

### 缺陷 1：提交路径缺少写中间 uberblock 前的持久化屏障

- 现象：首次写入中拔盘测试重插后 `fsck` 报 `zil: bad`，`error: ZIL block checksum/header invalid at offset 33341440 (depth 0)`，`result: dirty`。
- 根因：`commit_pre_uberblock` 写完元数据、ZIL 提交块与 spacemap 后直接写中间 uberblock 并 flush；真实 USB 可能乱序落盘，使 uberblock 先到介质，而其 `zil_head_bp` 指向的 ZIL 块尚未完整持久化。
- 修复：新增 `EgfsSpa::flush_device()`；`commit_pre_uberblock` 在写中间 uberblock 之前调用 flush，失败时释放已分配块并返回 `None`。
- 回归：E3 新增 `ReorderCrashDevice` 与 `commit_flushes_zil_before_intermediate_uberblock`，模拟 uberblock 先于脏 ZIL 落盘，修复前失败、修复后要求提交前 flush 且 fsck 干净。

### 缺陷 2：重新格式化未清理旧 uberblock 环形槽

- 现象：对使用过的 U 盘二次格式化后，验收创建快照返回 `err AlreadyExists`。
- 根因：`format_on_device` 只在 `txg=1` 槽写新 uberblock，未清理 128 个环形槽；挂载扫描全部槽并选择最大有效 txg，选中了旧文件系统的高 txg uberblock，旧快照名复活。
- 修复：新增 `EgfsSpa::clear_uberblock_ring()`，在写 spacemap 与新 uberblock 前将全部 uberblock 槽清零并 flush。
- 回归：E3 新增 `reformat_invalidates_previous_uberblock_slots`，验证同一镜像二次格式化后旧文件不可读、旧快照名不冲突且 fsck 干净。

## 定向回归读数

- `cargo test --manifest-path host-tests/Cargo.toml --test egfs_e3_test --target-dir other/target`：9 passed，0 failed（含新增两项回归）。
- `cargo clippy --manifest-path host-tests/Cargo.toml --lib --bins --tests --target-dir other/target -- -D warnings -W clippy::pedantic`：通过。
- release 二进制重新构建后，最终一轮格式化 + 混合负载 + 物理重插 + 写入中拔盘全部通过；最终轮 `large.bin` sha256 与上表一致。
- 完整七门槛：`./ci/build.sh all` 6/6 通过；`bash ci/audit.sh full` exit 0（含 clippy/fmt/QEMU/Lockbud 等全腿）；`make test-host` exit 0；`make test-kernel-host` 782 passed；`make -f Makefile.ci ci-rustdoc` 双架构 PASS；`./scripts/qemu_boot_test.sh all` 2/2 通过且 P-62 feature 运行维 4/4；`git diff --check` 干净。

## 边界说明

- 本轮真实 U 盘验证覆盖 Linux FUSE raw 后端、物理重插持久化与写入中拔盘恢复。
- Edgine 目标机侧沿用 E5 的核心级跨 OS 双向镜像验收（同一核心、文件后端），未在 Edgine 内核目标机上直接挂载该 U 盘；Edgine 内核块设备扫描默认分区起始为 LBA 16384（或读取 ANTX 签名），与本轮整盘 LBA 0 的 EGFS 布局不同，若需内核直接挂载 U 盘需另行统一分区偏移契约。
- USB 闪存存在写缓存与磨损，不作为掉电一致性的唯一证据；掉电注入仍以 E3 failpoint 与随机掉电测试为准。