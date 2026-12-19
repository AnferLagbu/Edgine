# EGFS 有界资源与按需付费工程

> 本计划把 [egfs-budgeted-design.md](../design/egfs-budgeted-design.md) 落成可执行批次：先冻结设计口径，再从核心去耦、索引与持久化、崩溃恢复、资源预算和跨 OS 适配逐批推进。

## 工程计划 A: EGFS 有界资源与按需付费

### 背景

- **定位缺口**
  - 描述：现有 [`egfs-portability-project.md`](./egfs-portability-project.md) 只规定可移植性与可靠性；没有把“近似 ZFS 语义但少付 ZFS 代价”和按需付费写成可验收约束，实施时容易做成 ZFS 简化版或特性拼盘。
  - 方案：以 [egfs-budgeted-design.md](../design/egfs-budgeted-design.md) 为设计立场，新增本计划跟踪资源预算与差异化能力；E1–E6 仍由可移植性计划持有。
  - 状态：[X]

- **内存与写放大风险**
  - 描述：现有 `EgfsArc` 以条目数封顶而非字节预算，挂载时整份元数据反序列化常驻；去重 DDT 不在主路径但代码仍在；完整 ZFS 的 ARC/DDT 代价不能照搬。
  - 方案：M 轨独立治理字节预算、按需元数据、dirty/ZIL 上限与压力回收；去重保持不默认、不进主路径。
  - 状态：[]

### 目标

- **ZFS 级语义、显式代价**
  - 描述：保留 COW、端到端校验、TXG 提交点、持久快照与 ZIL 回放；同时所有常驻资源有明确预算与可观测指标。
  - 方案：以 P0 文档冻结为起点，按 P1 核心去耦 → P2 索引层 → P3 盘上 v2/快照 → P4 事务与恢复 → M 轨资源预算 → P6 控制面 → P7 FUSE 的顺序推进。
  - 状态：[]

- **按需付费**
  - 描述：按数据集启用校验算法、压缩、同步写与快照策略，未启用特性不产生常驻结构。
  - 方案：在 v2 元数据中落 `compat/ro_compat/incompat` 特性位与数据集档位；关闭路径保持零额外分配。
  - 状态：[]

- **可验证正确性**
  - 描述：崩溃一致性通过块设备注入矩阵验证，不靠正常路径测试代替。
  - 方案：`EgfsBlockDevice` 后端支持掉电/部分写/乱序 flush 注入，数据、元数据、ZIL、uberblock 四类位置各采样。
  - 状态：[]

### 现状

- **设计文档已落地**
  - 描述：`docs/design/egfs-budgeted-design.md` 已写入有界资源、按需付费与取舍边界；可移植性设计已链接该立场。
  - 方案：下一步实施 E1 与 M 轨。
  - 状态：[X]

- **ARC 字节预算第一片已落地**
  - 描述：`EgfsArc` 增加 `max_bytes`、`init_bytes` 与字节淘汰/超大单条拒绝；`spa.rs` 初始化改为默认 4 MiB 字节预算；新增两条内核单测覆盖字节淘汰与超大拒绝。
  - 方案：后续补元数据按需加载、压力收缩入口与预算可配置面。
  - 状态：[X]

- **资源预算 M 轨阶段一已落地**
  - 描述：新增显式 `EgfsBudget` 与 `EgfsResourceStats`；ARC 修正数据/元数据字节统计并增加元数据子预算、脏块不可淘汰与高/低水位压力收缩；元数据块经 ARC 缓存；提供 `Egfs::format_with_budget`/`open_with_budget`/`set_budget`/`resource_stats`/`shrink_arc`；文件写 dirty 超限提前提交或拒绝、ZIL 记录数超限提前提交、快照数量超限拒绝创建；新增 ARC 内核单测与 `egfs_budget_test` 宿主测试。
  - 方案：下一阶段补挂载按需加载对象/目录/xattr/spacemap、完整元数据 dirty 记账与持久 spacemap/旧 COW 块回收。
  - 状态：[X]

- **持久 spacemap 与旧 COW 块回收已落地**
  - 描述：新增 `spacemap.rs` 把每个 vdev 的 metaslab 位图以双槽校验快照写入标签区之后、metaslab 之前的保留区（不参与分配，避免自指）；挂载优先按与 uberblock 同 txg 的位图精确恢复，缺失时回退分配水位；`block_tree` 在 COW 替换路径登记过期叶块/间接块，删除文件与同步整树重写登记旧树；`sync` 先落提交前 spacemap 再写中间/最终 uberblock，提交成功后仅在无快照/克隆引用时批量回收并写提交后 spacemap；快照存在期间保留旧块，回滚保守丢弃队列避免误释放恢复根仍引用的块；同时修正硬链接删除会提前释放共享对象数据树的问题。
  - 方案：新增 `host-tests/tests/egfs_spacemap_test.rs` 与 `spacemap.rs` 单测覆盖覆盖写/删除回收、冷挂载复用、快照保护与销毁回收、回滚安全；后续补按需元数据加载与完整元数据 dirty 记账。
  - 状态：[X]

- **按需元数据加载与完整元数据 dirty 记账已落地**
  - 描述：新增 `meta_lazy.rs` 与块树区间读取，v2 挂载仅读取固定头与快照/克隆表头；对象按 `obj_id` 二分加载并以墓碑叠加层表达删除，目录与 xattr 首次访问按组件加载；回滚与克隆恢复复用同一懒加载入口，同步提交成功后释放物化缓存并安装新头部描述；`EgfsResourceStats` 拆分 `dirty_data_bytes` 与 `dirty_metadata_bytes`，对象按脏 id 去重计 202 字节、目录/xattr/快照/克隆表按当前编码长度估算，文件创建/写入/删除/重命名/链接/权限时间/xattr/快照/克隆等变更均记账；操作前按组件完整编码规模投影（含待新增对象与目标对象脏标记），超限先提前提交，同步后仍超限返回资源不足并不落脏；新增 `egfs_meta_lazy_test` 与元数据 dirty 预算测试。
  - 方案：覆盖挂载不物化整表、按路径读取与干净对象不写叠加层、删除/重命名/覆盖写与基底合并、提交后缓存释放、回滚/克隆懒加载，元数据重复修改去重、提前提交，以及单个元数据组件同步后仍超预算时被拒绝且脏字节归零；文档明确提交期仍需全量物化的边界。
  - 状态：[X]

- **E3 已完成**
  - 描述：P1/E1 核心去耦、P2/E1.5 索引层、P3/E2 盘上 v2/快照/xattr、P4/E3 事务/ZIL/恢复与资源预算 M 轨均已收口；控制面（P6/E4）与 FUSE（P7/E5）亦已随可移植性计划 E0–E6 收口完成，`EG_SNAPSHOT_*` 零命中，`tools/egfs-fuse` 与跨 OS 镜像验收落地。
  - 方案：本计划随可移植性工程收口；后续「架构原生 syscall 编号」等待用户确认后启动。
  - 状态：[X]

### 方案

- **P0：设计冻结与文档**
  - 描述：写回设计立场并建立本计划，更新可移植性计划的启动状态。
  - 方案：新增 `docs/design/egfs-budgeted-design.md`、本计划，链接到 `egfs-portability-design.md`；不改 `AGENTS.md`。
  - 状态：[X]

- **P1 / E1：核心去耦**
  - 描述：核心可在 host 上独立编译运行，脱离 Edgine 驱动、全局单例、SGEG/FREG。
  - 方案：新增 `functions/fs/egfs/portable/`（`EgfsBlockDevice`、`EgfsIoError`、`EgfsError`、锁抽象与 host `MemVdev`/`FileVdev`）；`EgfsVdev` 持有注入设备；核心提供 `Egfs::open/format` 实例 API，`EgfsService` 留在 Edgine 适配器持有 `OnceCell`。
  - 状态：[X]

- **P2 / E1.5：索引层**
  - 描述：把 `Vec` 对象表、固定 ZAP、单 BP 改为可扩展索引。
  - 方案：持久对象表 + 稀疏索引；可增长 ZAP；多级间接块树与 COW 路径；metaslab 配持久 spacemap 与旧块回收。
  - 状态：[X]（稀疏对象表、可增长 ZAP、多级 COW 块树、持久分配水位、双槽持久 spacemap 与旧 COW 块延迟回收均已落地）

- **P3 / E2：盘上 v2、快照与 xattr**
  - 描述：快照从内存表变为持久对象，元数据可演进。
  - 方案：`HVM2` + feature 位；持久快照表、克隆数据集表与两阶段销毁；真实值 xattr；v1 只读兼容。
  - 状态：[X]

- **P4 / E3：事务、ZIL 与恢复**
  - 描述：txg 提交点、持久 WAL 回放与 fsck/scrub 闭合。
  - 方案：txg 四阶段显式化；`zil_persist` 接入写路径和挂载回放；幂等记录；fsck/scrub；掉电注入测试。
  - 状态：[X]

- **P5 / M：资源预算**
  - 描述：字节预算 ARC、按需元数据、dirty/ZIL 上限与压力回收。
  - 方案：对现有 `EgfsArc` 增加字节计数、高/低水位与 `shrink(need_bytes)`；挂载只读根与快照表头；增加预算配置与统计指标；把 `spa.rs` 的固定 `arc.init(256)` 改为字节预算入口。
  - 状态：[X]（阶段一：ARC 字节记账/元数据子预算/压力收缩、显式预算配置与统计、dirty 写提前提交/超限拒绝、ZIL 与快照上限；阶段二：持久 spacemap 精确恢复与旧 COW 块延迟回收；阶段三：按需元数据加载与完整元数据 dirty 记账；后续进入 P6/E4 控制面与 P7/E5 FUSE）

- **P6 / E4：控制面与 UAPI**
  - 描述：快照控制走目录 fd `ioctl` 与 CLI，退役 `EG_SNAPSHOT_*`。
  - 方案：共享 UAPI 结构；`EGFS_IOC_SNAPSHOT_*`；外部 Linux 程序零私有号依赖。
  - 状态：[X]

- **P7 / E5：Linux FUSE 适配**
  - 描述：同一 v2 镜像在 Edgine 与 Linux 双向挂载。
  - 方案：用户态 `egfs-fuse`，文件/loop 块后端，先保证 mount、读写、快照、xattr 正确。
  - 状态：[X]（`fuser` 0.21.0 适配器、`tools/egfs-fuse`、跨 OS 双向镜像 e2e 与性能基线已归档）

### 待办

- **P0 文档落地**
  - 描述：设计册、计划册与链接更新提交。
  - 方案：跑文档路径检查与 `ci/audit.sh full` 后提交。
  - 状态：[]

- **P1 / E1-a 块设备注入边界第一片**
  - 描述：新增 `portable/block.rs` 定义 `EgfsBlockDevice` 与负 errno 约定；新增 `kernel_device.rs` 内核适配器；`EgfsVdev` 持有注入设备，`EgfsSpa` 新增 `add_vdev_with_device`，vdev/spa 的读写/屏障已走 trait。
  - 方案：后续把 `egfs_data.rs` 的扫描/热插拔 I/O 迁到适配器入口，并把核心从全局单例拆为实例。
  - 状态：[X]

- **P1 / E1-b egfs_data 块访问迁到适配器**
  - 描述：`egfs_data.rs` 的磁盘扫描、签名探测、容量探测、格式化与热插拔不再直调 `block::*`，统一经 `KernelBlockDevice` 与 `EgfsBlockDevice`；`kernel_device.rs` 增加设备计数诊断入口。
  - 方案：下一步在 `egfs_data` 之上拆出可实例化的 `Egfs` 核心，并把 Edgine 的驱动发现/恢复注册留在适配器。
  - 状态：[X]

- **P1 / E1-c 可移植设备与核心实例 API**
  - 描述：`portable/` 新增 `error.rs`（OS 无关 `EgfsError`）、`lock.rs`（内核 `IrqSpinLock` / host `std::sync::Mutex` 抽象）、`mem.rs`（`MemBlockDevice`）与 host 侧 `file.rs`（`FileBlockDevice` 镜像）；`egfs_core.rs` 新增 `Egfs::format/open` 实例 API，`EgfsData` 支持 `new()` 与注入块设备的格式化/挂载；新增 `host-tests/tests/egfs_core_mount_test.rs`，验证内存盘与镜像文件上的 format/open/目录/读写/重挂持久化。
  - 方案：下一步把 `EgfsData` 的 Edgine 磁盘扫描、FREG 注册与 `get_egfs()` 单例收进 `EgfsService` 适配器，核心只保留实例状态与注入设备路径。
  - 状态：[X]

- **P1 / E1-d Edgine 适配器收口**
  - 描述：新增 `egfs_service.rs`，由 `EgfsService` 持有 `Egfs` 核心实例、全局 `OnceCell`、磁盘发现与分区状态；原 `EgfsData` 上的磁盘扫描、初始化、格式化/挂载驱动器、热插拔、分区容量探测、FREG 回调与 `get_egfs()` 单例全部迁入适配器；`FileSystem` 实现改挂在 `EgfsService`，经 `Deref` 暴露核心数据面；host 测试的 `get_egfs` 导入切到 `egfs::entry`。
  - 方案：E1 出口达成；下一步按依赖进入 E1.5 索引层最小实现，`spa.rs` 的 `add_vdev` 兼容入口留待后续评估。
  - 状态：[X]

- **P2 / E1.5 索引层最小实现**
  - 描述：`EgfsObjSet.objects` 改 `BTreeMap` 稀疏对象表并支持 `alloc_obj_at`；`EgfsZap` 改为可增长分桶哈希并支持 `EZAP` 编解码；新增 `block_tree.rs` 多级 COW 块指针树，文件数据与对象表/目录流均经块树读写落盘；uberblock 持久化分配水位并在冷恢复时重放占用，修复重挂载后 COW 写覆盖存活块的问题。
  - 方案：新增 `host-tests/tests/egfs_index_test.rs` 覆盖 10 万目录项、百万步长稀疏对象号、多级块树跨块覆盖与冷恢复、2 GiB 稀疏文件与长名目录持久化；后续由 E2 在其上构建 v2 元数据与快照表。
  - 状态：[X]

- **P1 源码调研**
  - 描述：按 AGENTS §10 读完 `egfs_data.rs`、`spa.rs`、`vdev.rs`、`dmu.rs` 的调用面，确定 `portable/` 最小接口。
  - 方案：先建 trait 与适配器，逐点替换 `block::hdd_*` 调用。
  - 状态：[]

### 决策记录

- **DECISION-101**
  - 描述：采用“有界资源 + 按需付费 + 可验证正确性”作为 EGFS 差异化主线，不追求完整 ZFS 功能面。
  - 方案：取舍理由见 [egfs-budgeted-design.md](../design/egfs-budgeted-design.md)；完整 zpool/RAIDZ/加密/远程复制与默认去重不进入第一波。
  - 状态：[X]

- **DECISION-102**
  - 描述：资源预算作为独立 M 轨，从 P1 并行并在 P4 前完成基础版。
  - 方案：避免内存治理被推迟到收口阶段；预算配置随挂载参数与指标暴露。
  - 状态：[X]