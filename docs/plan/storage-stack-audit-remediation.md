# 存储栈专项核查整改（机械硬盘通路）

> **输入**：外部提交的 `Edgine-Storage-Stack-Audit.md`（`main` 2026-11-20 快照，纯静态审计，未编译、未 QEMU、未接真机）。报告正文保持只读，本册只承接可执行发现。
>
> **处置原则**：S1 是数据正确性缺陷，先修；S2–S5 不冒充已完成，按触发条件后置。
>
> **基线**：HEAD `c2c3ea34`（`feat(mm): 实装匿名 MAP_SHARED 共享页对象`）。

## 处置总表

| 编号 | 发现 | 优先级 | 状态 | 处置 |
|---|---|---|---|---|
| S1 | ATA 容量按 LBA48 解析、I/O 只走 LBA28 | P0 | `[X]` | 本册 §S1，已修并验证 |
| S2 | 无 MBR/GPT 分区表解析，已有数据盘读不了 | P1 | `[~]` | 0.1 明确“仅整盘专有卷”；读已有数据盘单独立项 |
| S3 | USB MSC 只有协议层，无 Bulk 数据阶段与 `BlockDevice` | P1 | `[~]` | 保持现状，模块头标注未实现，不对外宣称支持 |
| S4 | `BlockDevice` 只有单扇区同步语义，缓冲区长度未定义 | P1 | `[~]` | 先补契约文档与实现断言，再做批量 |
| S5 | 512 字节扇区硬编码、ATA 覆盖窄、USB READ(10) 上限 | P2 | `[~]` | 随 4Kn / USB 真实硬件接入处理 |

---

## S1 ATA 容量与寻址位宽一致

- **描述**：`ata.rs` 的 `identify_capacity()` 优先取 IDENTIFY word 100–103 的 LBA48 容量，但 `read_sector`/`write_sector` 只发 `0x20`/`0x30`（LBA28），地址寄存器只写低 28 位；`AtaBlockDevice::blk_read` 只有 `sector > u32::MAX` 守卫。>128 GiB 的 PATA 盘会被上报为全容量，越过 2^28 扇区后高位被丢弃并静默回绕到盘头。
- **方案**：
  1. IDENTIFY word 83 bit 10 判定 LBA48 能力；仅支持时采用 word 100–103 的 48 位容量，否则只信 word 60–61 的 LBA28 容量。
  2. `read_sector`/`write_sector` 的 LBA 参数改为 `u64`；`lba >= 2^28` 走 `READ/WRITE SECTORS EXT`（`0x24`/`0x34`），按 LBA48 顺序写高 8 位地址寄存器后再写低 24 位。
  3. 新增 `device_for_io()`：驱动器不存在、`lba >= total_sectors`、或无 LBA48 能力却使用 `>= 2^28` 地址时一律返回错误，不回绕。
  4. `AtaBlockDevice::blk_read/blk_write` 改用 `sector >= self.total_sectors` 边界，删除 `u32::MAX` 这一层不充分的守卫。
- **状态**：[X]
- **详情**：
  - 改动文件：`src/kernel/functions/driver/storage/ata.rs`。
  - 回归测试：`test_identify_capacity`（无 LBA48 时不采信 word 100–103）、`test_lba48_high_bytes`（高 24 位寄存器字节序）、`test_lba_command_boundary`（2^28 边界切 `0x24`/`0x34`）、`test_device_for_io_rejects_lba28_overflow_without_lba48`（越界/能力不足拒绝）。
  - 负控制：把 `read_command()` 改回恒 `ATA_CMD_READ_SECTORS`，`test_lba_command_boundary` 实测 `left: 32, right: 36` 失败；把 `identify_lba48_supported()` 改为恒 `true`，`test_identify_capacity` 在“未声明 LBA48”断言处失败。两处均已还原，当前 10 项 ATA 单测全绿。
  - 门禁：`cargo test --workspace --features host-test --lib`（kernel host 全量，0 failed）；x86_64 / aarch64 `ci/build.sh` 与 clippy pedantic 均通过；kernel fmt 通过。
  - 边界：本次只修 ATA PIO 的 LBA 位宽一致性，不改变 AHCI/NVMe/virtio-blk，也不实现 S2–S5。

---

## S2 已有数据盘的分区表解析

- **描述**：全仓无 MBR/GPT 解析，EGFS 只认自身 uberblock；插一块已有 Windows/Linux 数据的盘，内核能读扇区但看不见文件。
- **方案**：产品口径先二选一——① 在 README/限制表明确“EGFS 仅支持整盘专有卷”；② 实现 MBR+GPT 只读解析并只挂支持的分区。选择②时单独立项，不在 S1 提交内夹带。
- **状态**：[~]
- **详情**：触发条件 = 0.1 对外宣称“可读已有数据盘”，或首个真实用户数据盘进入验收；目标版本 = 待用户裁定；责任面 = `functions/fs` + `functions/driver/storage`。

## S3 USB 大容量存储数据通路

- **描述**：`mass_storage.rs` 只有 CBW/CSW 与 SCSI 命令构造，Bulk IN/OUT 数据阶段、`impl BlockDevice` 与枚举调用均缺失；注释承诺“Phase E 集成时使用”但全仓零引用。
- **方案**：要么接完 Bulk 端点状态机并注册块设备，要么在模块头标注 `UNIMPLEMENTED: Phase E` 并删除“已调用”的误导性承诺；不把 USB 移动硬盘写进当前能力宣称。
- **状态**：[~]
- **详情**：触发条件 = USB 移动存储进入发布范围或用户明确要求；目标版本 = 待排期；责任面 = `functions/driver/usb`。

## S4 块设备契约的缓冲区长度语义

- **描述**：`BlockDevice` 只声明“从指定扇区读取数据到缓冲区”，未定义 `buf.len()` 必须为 512 倍数；AHCI/ATA/virtio/NVMe 实现均按单扇区硬编码，传入 4 KiB 缓冲时只填首 512 B 仍可能返回成功。
- **方案**：先在 trait 文档与实现中断言 `buf.len() >= 512 && buf.len() % 512 == 0`，再评估 `blk_read_multi`/`blk_write_multi`；批量只能建立在明确契约上。
- **状态**：[~]
- **详情**：触发条件 = 出现批量 I/O 调用方或块设备性能专项；目标版本 = 0.2 前评估；责任面 = `functions/egdf` + 各块设备实现。

## S5 扇区尺寸与覆盖一致性

- **描述**：`SECTOR_SIZE = 512` 在 ATA/AHCI/NVMe/virtio 多处硬编码；ATA 仅 x86_64 启动期探测；USB `READ(10)` 的 32 位 LBA 上限为 2 TiB。
- **方案**：4Kn 盘按 IDENTIFY word 106 / NVMe LBAF 探测，至少判为“不支持”而非误用；USB 接线时补 `READ(16)`/`WRITE(16)`；ATA 热插拔不在 0.1 承诺内。
- **状态**：[~]
- **详情**：触发条件 = 4Kn 盘或 >2 TiB USB 盘进入真实验收；目标版本 = 按硬件到位时间；责任面 = `functions/driver/storage` + `functions/driver/usb`。
