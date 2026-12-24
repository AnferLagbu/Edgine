# 0.1 后五条工程线编排

> 本册把“344 项零引用接线、Linux syscall 语义、SGEG v2、FREG v2、EGFS 可移植性”排成有依赖的批次；不改变 0.1 DP-0..DP-7 的发布口径，也不把 0.1 后置项偷偷拉回发布面。

## 编排原则

- **消费者驱动，不按审计计数接线**
  - 描述：344 项 R 是“零引用事实 + 触发条件”的台账，不是 344 个待办 KPI。只有真实 syscall、驱动、文件系统或诊断路径需要它时才接线；没有消费者就保留、删除或替换，不造“只为让审计变绿”的调用点。
  - 方案：先做 R0 分档，把“可立即接线 / 随工程线接线 / 诊断面 / 硬件原语保留 / 替换删除”分开；后续每批只消费对应档。
  - 状态：[]

- **共享所有权面串行，独立面并行**
  - 描述：LC、SG、FG、EG 都会碰 `proc`、`fs/vfs`、`syscall` 的同一批所有权面。四条线同时大改会产生锁序、ABI 与语义冲突。
  - 方案：LC 先稳定 Linux ABI 与进程/文件语义；SG 再做判定出口与标签；FG 再做恢复域；EG 的 E1/E1.5 可提前并行，E4 起等 SG 的出口收敛。
  - 状态：[]

- **一批一提交，一批一门槛**
  - 描述：每条线按可独立回滚的批次推进，不把 SG/FG/EG 混成一个大提交。
  - 方案：每批跑 AGENTS §2.3 七门槛；实验路径用 feature 或显式开关，默认关闭；禁止 `#[allow(dead_code)]` 与测试专用接线。
  - 状态：[]

- **0.1 不自动扩容**
  - 描述：当前 `v0.1-scope-register.md` 把 LC-1/LC-2、SGEG、FREG、EGFS 可移植性列为明确后置；DP-7 的出口也没有要求 344 项全部接线。
  - 方案：本册按“0.1 后”编排。若要把某条线拉进 0.1，先改范围登记与 DP-7 出口，再由用户明确决定；AI 不自行扩大发布面。
  - 状态：[]

## R 线：344 项零引用接线

- **R0：344 项按真实消费者分档**
  - 描述：当前 HEAD 的 `audit_unwired_pub_fn.py` 仍是 `R1=344`、`HIGH=0`、`R2/R3/R4=0`；DP-4 的 `matched=344` 只代表台账闭合，不代表已接线。DP-5 只改 host 测试，没有生产接线。
  - 方案：逐项只回答“谁在真实路径上需要它”，分成五档：
    - `R-A 可立即接线`：已有 syscall/功能路径，只缺最后消费者。
    - `R-B 随工程线接线`：由 LC/SG/FG/EG 的批次消费。
    - `R-C 诊断/可观测`：等 procfs/sysfs/debug 导出面。
    - `R-D 硬件原语/规范完整性`：保留，不强制造消费者。
    - `R-E 替换/删除`：SGEG v2、FREG undo 时代等由重写批次替换或删除。
  - 状态：[]
  - 详情：只把 `R-A`/`R-B` 落成 `docs/plan/r-wiring-batches.md`，每项写批次号、消费者、验收命令；`R-C`/`R-D`/`R-E` 继续留在 [`dp4-zero-ref-disposition.md`](./dp4-zero-ref-disposition.md) 与 B-6 台账，不复制第二份清单。R0 不改代码。

- **R1：LC 消费的接线**
  - 描述：`functions/proc`、`functions/ipc`、`functions/fs`、`functions/net` 中随真实 musl/glibc 应用暴露的 R 项。
  - 方案：随 `LC-1`/`LC-2` 的每个程序矩阵项补生产调用点；每接一项，同步从 B-6 的零引用集合消失。
  - 状态：[]

- **R2：SG 消费的接线**
  - 描述：SGEG 12 项冻结 R，以及 `exec`、`open`、`mount`、`link`、`process_vm`、`kill` 判定点上的零引用面。
  - 方案：SG-1 出口收敛与 SG-2..SG-6 批次统一处理；旧 `SYS_SGEG_*` 不接线，直接删除。
  - 状态：[]

- **R3：FG 消费的接线**
  - 描述：`privileged/freg` 14 项 R 与 `functions/freg` 的策略/健康监测面。
  - 方案：FG-1..FG-6 按 FREG v2 的 crate 边界重写或替换；undo 时代条目删除，不保留兼容壳。
  - 状态：[]

- **R4：EG 消费的接线**
  - 描述：`functions/fs` 与 `functions/driver` 中随 EGFS 核心去耦、块设备后端、索引层、ZIL/fsck、ioctl、FUSE 暴露的 R 项。
  - 方案：E1/E1.5 先接 host 可测的纯核心面；E2/E3/E4/E5 再接块设备、控制面与跨 OS 适配。
  - 状态：[]

- **R5：诊断与硬件原语残留**
  - 描述：`privileged/arch`、`privileged/driver`、`privileged/sync`、`privileged/idt` 中大量寄存器读出、异常统计、硬件规范完整性面。
  - 方案：有 procfs/sysfs 导出面时按 `R-C` 接；没有消费者时按 `R-D` 保留并写明“不接线不是缺陷”。不把 `INFO=0` 作为验收目标。
  - 状态：[]

- **R5 前置：procfs VFS 挂载**
  - 描述：procfs 已注册为 VFS `FileSystem`，生产 init 在 `/dev` 之后挂载 `/proc`，双架构用户态 e2e 通过；它同时是 R-C 诊断面的前置。
  - 方案：按 [procfs VFS 挂载工程](./procfs-vfs-project.md) 的 PF-0..PF-5 推进完成；本册只保留依赖关系，不重复批次细节。
  - 状态：[X]

- **R 线验收**
  - 描述：审计读数不是越低越好，而是“该接的接、该删的删、该保留的有理由”。
  - 方案：每批记录 `python3 scripts/audit_unwired_pub_fn.py --json` 的 `INFO`、`HIGH`、`R2/R3/R4`、B-6 `matched/stale/missing`；硬判据仍是 `HIGH=0`、`R2/R3/R4=0`、B-6 对账无漂移；`INFO` 允许因 `R-D` 保留而大于 0。
  - 状态：[]

## LC 线：Linux syscall 语义补齐

- **现状**
  - 描述：`LC-0` 已收口（poll/ppoll、epoll_wait、select/pselect6、双架构 `[COMPAT]`）；`LC-1`/`LC-2` 与 `LC-3` 均已落地（`LC-3` 于 2026-12-22 按要求直接收口）。当前“syscall 补齐”不是补编号，而是补真实程序的语义深度。
  - 方案：以 [`linux-compat-maintenance.md`](./linux-compat-maintenance.md) 为唯一状态源，不另造一套 LC 编号。
  - 状态：[X]

- **LC-1：musl 真实应用**
  - 描述：pthread、dlopen、Alpine 多 applet、多库/rootfs 布局四项。
  - 方案：先 `LC-1-a` pthread 与 `LC-1-b` dlopen，再 `LC-1-c`/`LC-1-d`；夹具预编译、记录来源/哈希；每项 x86_64 先绿，再 aarch64；串口 `[COMPAT]` fail-closed。
  - 状态：[X]
  - 详情：`LC-1-a`..`LC-1-d` 四项均已收口，双架构 QEMU 与七门槛全绿；详见 [linux-compat-maintenance.md](./linux-compat-maintenance.md)。

- **LC-2：glibc 兼容深度**
  - 描述：静态 glibc、dlopen 广度、多库/loader 搜索链、小型用户态四项。
  - 方案：顺序 `LC-2-a` 静态 glibc → `LC-2-b` dlopen 广度 → `LC-2-d` 多库/cache → `LC-2-c` coreutils/bash/python3 小型用户态；不把“hello 通过”当应用面。
  - 状态：[X]
  - 详情：`LC-2-a`、`LC-2-b`、`LC-2-c` 与 `LC-2-d` 四项均已收口（`LC-2-b`：双架构 glibc dlopen 五场景 `RTLD_GLOBAL`/构造析构/TLS 卸载/缺失依赖/互相引用；`LC-2-c`：双架构 Debian trixie coreutils 五件 + `bash -c` + `python3.13 -c` 最小 stdlib 任务，配套修复 uaccess 按需补页、statx 类型位、page cache 与 ramfs 容量；`LC-2-d`：双架构默认路径/`libm`/`libz`/多级 NEEDED/`RUNPATH`/`RPATH`/`LD_LIBRARY_PATH`/`ld.so.cache` 与 loader `--inhibit-cache` 正反对照；均经真实 QEMU 负控制、宿主测试与七门槛全绿；详见 [linux-compat-maintenance.md](./linux-compat-maintenance.md)）。

- **LC-3：平台 ABI 深度**
  - 描述：VDSO/hwcaps/`AT_PLATFORM`、clone3 高级字段、扩展 rseq、匿名共享内存。
  - 方案：2026-12-22 用户明确不再等待触发消费者，直接落地 `LC-3-a/b/c`；`MM-01` 已由 R1-3 收口。
  - 状态：[X]
  - 详情：`LC-3-a` 最小 vDSO（共享 4K ELF64 页、双架构符号桩、`AT_SYSINFO_EHDR`）+ 真实 hwcaps/`AT_PLATFORM`；`LC-3-b` clone3 `set_tid`（根 ns，size 0/1，PID 1..255）与 `CLONE_INTO_CGROUP`（cgroupfs 目录 fd 解析，含 EBADF/ENOTDIR/ENOENT 负例）；`LC-3-c` 33B 扩展 rseq（`node_id`/per-mm `mm_cid` 与刷新）；均带宿主测试与双架构 QEMU 标记（`[LC3] AUXV`、`[CLONE3]`、`[COMPAT] LC3 RSEQ`），详见 [linux-compat-maintenance.md](./linux-compat-maintenance.md)。

- **LC 线验收**
  - 描述：每条 LC 条目必须同时有宿主测试、双架构 QEMU `[COMPAT]` 标记与失败分支；禁止只凭退出码 0 判绿。
  - 方案：新增/修改公共 syscall 时同步 `unimplemented-unwired-register.md` 与 `syscall-followup.md`；保持 `R2=0`。
  - 状态：[]

## SG 线：SGEG v2 重写

- **现状**
  - 描述：设计已闭合，但代码仍是旧形态：`SYS_SGEG_*` 32 个常量、dispatch 中 45 处引用/33 条臂，身份持久化未接，启动零信任，审计链不抗篡改；DP-4 的 12 项 SGEG 面已按“v2 重写”冻结为 R。
  - 方案：以 [`sgeg-design.md`](../design/sgeg-design.md) 为设计立场，按 M1 四原语重写；现有 32 条 syscall 整体作废，不改造、不保留编号。
  - 状态：[]

- **SG-0：基线与出口清单**
  - 描述：先盘清 `exec`、`open`、`mount`、`link`、`process_vm`、`kill` 的现有判定点，以及 `open_by_handle_at` 绕过 `vfs_open_internal` 的出口数量。
  - 方案：输出“对象引用出口清单 + 判定点清单 + 32 条 syscall/用户库/测试引用清单”；不改代码。验收标准是出口数量可机械检查，最终收敛为 1 个 `authorize` 出口。
  - 状态：[]

- **SG-1：判定出口收敛**
  - 描述：把文件对象获取收敛到同一出口；`open_by_handle_at_syscall` 不得再自行解析句柄、构造 inode、分配 fd 而绕过判定。
  - 方案：先做无行为变化的出口统一；保留路径、错误码与 fd 语义；补“绕过路径已不存在”的负控制。此批放在 LC-1-a/LC-1-b 之后，避免与 loader/线程语义改动冲突。
  - 状态：[]

- **SG-2：四个原语**
  - 描述：内核只保留主体标签、客体标签、转移规则、判定四个原语；不解析策略文本，不认识标签名/权限名，只查编译好的定长表。
  - 方案：`Process` 增加独立 `label`（不复用 `pwm`）；定义客体标签查询 trait；`exec` 单输入转移（无规则即继承）；判定输入为 `(主体标签, 客体标签, 类别, 权限, 纪元)`；M1 用二值 + 域级 permissive。新增 syscall 数为 0。Linux `CAP_*` 由 ABI 适配层映射为语义权限，不在 SGEG 核心固化位号；`CAP_CHECKPOINT_RESTORE` 等具体接入按 `sgeg-design.md` 的“Linux 能力兼容的接入约定”执行。
  - 状态：[]

- **SG-3：进程客体**
  - 描述：进程作为第一个非文件客体，先接 `process_vm_readv/writev` 与 `kill`，用 `(pid, gen)` 防 PID 复用。
  - 方案：把 `process_vm` 的 uid 档替换为标签判定；`kill` 走同一判定；补允许/拒绝/permissive 三类测试与不对称访问负控制。
  - 状态：[]

- **SG-4：文件客体（路径派生）**
  - 描述：文件标签 = `f(挂载点, 路径前缀)`，不持久化，不依赖 EGFS xattr；接受 hardlink/rename/bind mount 下标签随路径变化的语义弱化。
  - 方案：mount 时传入挂载点标签；`open`/`exec`/`access` 走同一判定；`open_by_handle_at` 已在 SG-1 收敛；文档明确“不是 per-inode 等价”。
  - 状态：[]

- **SG-5：删除旧 syscall 与用户态面**
  - 描述：一次性删除 32 个 `SYS_SGEG_*`，同步清理 `src/user/lib/src/sys.rs`、测试、文档、ABI 边界锁与 453–463 撞号面。
  - 方案：先迁完调用方，再删常量/dispatch/wrapper；`rg "SYS_SGEG_" src host-tests` 零命中；`host-tests/tests/syscall_abi_boundary_test.rs` 更新保留集。
  - 状态：[]

- **SG-6：审计、策略样例与 e2e**
  - 描述：`/proc` 只读审计出口，只暴露结论；默认关闭，启用即强制；加载失败 fail-open 但留响亮证据。
  - 方案：仓库附三域示例策略（身份认证、网络入口、存储格式化）；先 permissive 收集“本会被拒”清单，再 enforcing；补 `open_by_handle_at`、rename/hardlink、setuid 顺序、fork 继承/纪元失效、process_vm/kill 的 e2e 与负控制。
  - 状态：[]

- **SG-7：M2 延后项**
  - 描述：socket 客体、provenance/委托深度、L2/L3 有状态判据、`Witness`、三值 Verdict、通用 `SecurityBlob` 等。
  - 方案：M1 明确不做；等第一阶段稳定且有真实输入源再立项。socket 按对端地址段映射，不引入连接跟踪。
  - 状态：[~]

## FG 线：FREG v2 重写

- **现状**
  - 描述：FREG 仍是恢复型预览版：`RecoveryDomain`、`UndoLog`、`RecoverableMutex`、分层恢复均在；`PROC_FREG_ROLLBACK_SAFE` 恒 `false`；设计已裁定 create 化重建、undo 废弃、`kernel-freg` 独立 crate，但没有可执行计划。
  - 方案：以 [`freg-design.md`](../design/freg-design.md) 的 S1–S6 为骨架，先立项与基线，再按 crate/状态机/feature 门控逐批切流。
  - 状态：[]

- **FG-0：立项、基线与故障注入口径**
  - 描述：把设计册的 S1–S6 落成可执行批次；盘点旧 undo 路径、`PROC_FREG_ROLLBACK_SAFE`、pmm/proc 快照、`kernel-freg` 依赖边与审计脚本登记点。
  - 方案：输出基线清单与回滚方案；明确 `KERNEL_FEATURES=freg` 默认关闭；不改代码。故障注入先按 livelock + watchdog NMI 模型建最小 harness，验收用不变式而非恢复率。
  - 状态：[]

- **FG-1：S1 纯类型外移**
  - 描述：新建 `src/kernel/freg/`，搬纯类型、`recovery_policy`、`cascade`，`Cargo.toml` 加 workspace 成员；`UndoEntry` 暂留。
  - 方案：纯移动 + re-export，零行为变化；六/七门槛全绿；单 commit 可 revert。
  - 状态：[]

- **FG-2：S2 定长 state + 纯状态机**
  - 描述：新增 `registry.rs`/`arbiter.rs`/`detect.rs`/`policy.rs`；privileged 新增 `state.rs` 持有 `FregState`；旧 `RECOVERY_MANAGER` 保持权威，shadow 双跑。
  - 方案：状态迁移表 unit test 覆盖全部合法/非法边；shadow 对比无差异；`make test-kernel-host` 全绿；不改生产路径。
  - 状态：[]

- **FG-3a：proc 快照生命周期**
  - 描述：FREG 复活后，`proc_freg_capture` 的 `NonNull<Process>` 快照必须 pin/refcount，否则 rollback 仍有 UAF；当前护栏恒 `false` 只是防误激活。
  - 方案：capture 对在册进程加引用，rollback 前校验槽位与代际，释放旧快照引用；确认安全后才允许把 `PROC_FREG_ROLLBACK_SAFE` 翻 `true`。pmm 侧同构快照一并评估。
  - 状态：[]

- **FG-3：S3 env/hw 注入 + feature 切流**
  - 描述：新增 `KernelEnv`/`KernelHw`；`recovery_try_recover_from_idt` 改走 `kernel_freg`，由 `feature = "freg"` 门控。
  - 方案：`KERNEL_FEATURES=freg` 真构建 + QEMU 真启动；panic 注入用例；feature 关闭时旧路径仍绿；失败即关 feature 回旧路径。
  - 状态：[]

- **FG-4：S4 删除 undo 时代文件**
  - 描述：删 `undo_log.rs`，剥 `UndoEntry`，确认 `recoverable.rs`/`audit_export.rs`/`reset_config.rs` 已在 S1–S3 删除；更新审计基线。
  - 方案：全仓零引用、`audit_dead_code_comment.py` 零新增、七门槛全绿；单 commit revert。
  - 状态：[]

- **FG-5：S5 functions 收口**
  - 描述：`attribution.rs` 拆分（纯范围判定进 crate，SGEG 能力降级留 functions）；`health_monitor.rs` 由 `detect.rs` 承接后删除；`functions/freg/mod.rs` 退为薄 re-export。
  - 方案：`audit_functions_boundary.py` 白名单同步；host-tests 全绿；按文件 revert。
  - 状态：[]

- **FG-6：S6 审计/CI 与实证**
  - 描述：审计脚本登记点、TCB 占比、耦合基线、missing-docs、lockbud、fmt 全部纳入新 crate；故障注入按四类 oracle 验收。
  - 方案：`bash ci/audit.sh full` 全绿；结构段/整体时限按设计硬顶；100% 不变式通过才可宣称恢复语义成立。
  - 状态：[]

- **FG 依赖**
  - 描述：FG-1 可在 LC 后段并行；FG-2 起在 SG-2 后；FG-5 依赖 SGEG v2 的策略接口稳定；FG-3 起在 EGFS E2 后，避免恢复域对着 v1 盘上格式写死。
  - 方案：不把 FREG 与 EGFS 格式变更放在同一批并行；FREG 的 EGFS/proc/net 初始域按 EGFS v2 的稳定接口接入。
  - 状态：[]

## EG 线：EGFS 可移植性

- **现状**
  - 描述：工程册 [`egfs-portability-project.md`](./egfs-portability-project.md) 的 E0、E1、E1.5、E2、E3、E4、E5、E6 已全部 `[X]`；核心经 `portable/` 在 host 独立运行，v2 持久快照/ZIL/fsck/scrub 落地，`EG_SNAPSHOT_*` 零命中，`tools/egfs-fuse` 与跨 OS 双向镜像 e2e/性能基线归档，文档与台账闭合。
  - 方案：本线收口；后续「架构原生 syscall 编号」的 EGFS 硬前置已解除，NS-0 基线已完成，见 [audit-native-syscall-baseline.md](../report/audit-native-syscall-baseline.md)。
  - 状态：[X]

- **EG-0：E0 设计冻结与基线**
  - 描述：确认设计册、计划册、`private-abi-retirement.md` 三者一致；记录 `get_egfs`、`hdd_read_sector`/`hdd_write_sector`、`snap_mgr`、`zil_persist`、`EG_SNAPSHOT` 的当前调用面。
  - 方案：`rg` 清单 + 文档 diff 与代码 diff 分离；E0 收口后才开 E1。设计册已有，不等于 E0 已验收。
  - 状态：[X]

- **EG-1：E1 核心去耦**
  - 描述：新增 `portable/` 的块设备 trait、错误、锁抽象；`EgfsVdev` 不再直调 `block::hdd_*`；`get_egfs` 收进 `EgfsService` 适配器；host `MemVdev`/`FileVdev` + `egfs_core_mount_test`。
  - 方案：无行为变化；`rg "privileged::driver::block" portable` 零命中；host 可 format/mount/read/write；Edgine 回归不变。此批可与 LC-1 并行。
  - 状态：[X]

- **EG-2：E1.5 索引层最小实现**
  - 描述：对象索引、目录 ZAP、文件块索引（`EgfsBlockPointer.level`）从 `Vec`/固定 256 项/单 BP 升级；支持稀疏对象号、多块/稀疏文件。
  - 方案：10 万目录项、100 万稀疏对象号、多 GB 文件的 host 测试；`egfs_index_test`；现有目录/文件语义不回归。
  - 状态：[X]

- **EG-3：E2 盘上 v2 与快照持久化**
  - 描述：`HVM2`、feature flags、快照表持久化、xattr 真实值、v1 只读兼容。
  - 方案：快照 create/list/destroy/rollback/clone + 重启恢复；clone refcount、`EBUSY`、未知 incompat 拒绝；host roundtrip。
  - 状态：[X]

- **EG-4：E3 ZIL 写入、回放、fsck/scrub**
  - 描述：ZIL 真正写盘并在 mount 时幂等回放；`egfs-fsck`/`egfs-scrub`；`FileVdev` failpoint + 1000 随机掉电点。
  - 方案：已提交 txg 不丢、未提交块可回收、`fsck` 干净；损坏 CRC/uberblock 能被拒绝或回退到上一有效槽。
  - 状态：[X]（ZIL 写盘/挂载回放、块校验和、在线 fsck/scrub 与引用修复、离线 CLI、failpoint 与 1000 随机掉电点均已完成）

- **EG-5：E4 UAPI、ioctl 与私有号退役**
  - 描述：`EGFS_IOC_SNAPSHOT_*` 控制面；目录 fd `ioctl`；删除 `EG_SNAPSHOT_*` 的常量/dispatch/wrapper/测试；外部 Linux 程序零私有号依赖。
  - 方案：ioctl 矩阵覆盖正常 + `EEXIST/ENOENT/ENOSPC/EBUSY/EINVAL/EPERM`；`rg "EG_SNAPSHOT" src host-tests` 零命中；ABI 边界锁更新。此批在 SG-1 出口收敛后做。
  - 状态：[X]

- **EG-6：E5 Linux FUSE 适配器**
  - 描述：`tools/egfs-fuse` 用文件/loop 块后端复用同一核心；同一 v2 镜像在 Edgine 与 Linux FUSE 双向挂载、读写、快照、回滚。
  - 方案：先只读 mount，再写/快照；不支持语义显式 `EOPNOTSUPP`；性能基线归档，不作第一波门槛。E5.5 真实 USB 只做手工门禁，不进 CI。
  - 状态：[X]

- **EG-7：E6 退役、文档与收口**
  - 描述：删旧入口、清台账、把 host core/FUSE/掉电测试接入 CI 或手工门禁；更新 `private-abi-retirement.md`、`progress-active-tasks.md`、`syscall-followup.md`。
  - 方案：代码零 `EG_SNAPSHOT`；文档与台账闭合；七门槛全绿。
  - 状态：[X]

## 批次与依赖

> 同一 Wave 的“主批次”按列写顺序串行；“可并行”列才是可同时开工的独立面。Wave 是排期窗口，不是“所有列同时动工”。

| 批次 | 主批次 | 可并行 | 出口 |
|---|---|---|---|
| Wave 0 | R0、SG-0、FG-0、EG-0 | EG-1（纯去耦） | 344 项分档完成；SG/FG/EG 基线可查；EG 核心可在 host 编译 |
| Wave 1 | LC-1-a、LC-1-b | EG-2（索引层） | musl pthread/dlopen 基线；EG 索引 host 测试 |
| Wave 2 | LC-1-c、LC-1-d、LC-2-a、LC-2-b、LC-2-d、SG-1、SG-2、SG-3 | FG-1（纯类型外移） | 外部应用矩阵首批；文件对象出口收敛；SG 四原语 + 进程客体；FG crate 骨架 |
| Wave 3 | LC-2-c、SG-4、SG-5、SG-6、EG-3、EG-4 | FG-2（shadow 状态机） | SGEG M1 收口；EGFS v2 + ZIL/fsck；FREG shadow 无差异 |
| Wave 4 | FG-3a、FG-3、FG-4、FG-5、FG-6、EG-5、EG-6、EG-7 | LC-3 已收口 | FREG create 化重建；EGFS ioctl/FUSE/退役；LC 深度项按触发 |
| Wave 5 | R5 残留、文档与审计收口 | — | R 线按档收口；五条线台账一致；0.1 后基线冻结 |
| 后续工程 | NS-0..NS-5（架构原生 syscall 编号） | — | EGFS E0–E6 已全部收口；NS-0 基线已完成，NS-1 待推进；详见 [native-syscall-numbering-project.md](./native-syscall-numbering-project.md) |

- **串行红线**
  - 描述：`SG-1` 不在 `LC-1` 前；`FG-3` 不在 `EG-3` 前；`EG-5` 不在 `SG-1` 前；`FG-5` 不在 `SG-2` 前。
  - 方案：共享 `proc/fs/vfs/syscall` 所有权面的批次不同时开工；独立面（EG-1/EG-2、FG-1）可并行。
  - 状态：[]

- **EGFS 后置工程：架构原生 syscall 编号**
  - 描述：保留共享一份 syscall 实现与分发，把编号表改成每架构原生 Linux 编号，删除 aarch64↔x86_64 运行时翻译表与 `PRIVATE_LEGACY_BASE` 伪私有段；EG/SGEG 私有号保持跨架构同号。
  - 方案：EGFS 的 [egfs-portability-project.md](./egfs-portability-project.md) E0–E6 已全部完成，前置解除；不并入五条线施工，NS-0 已完成基线，后续按 [native-syscall-numbering-project.md](./native-syscall-numbering-project.md) 推进 NS-1..NS-5。
  - 状态：[]

## 验收与回滚

- **每批统一门槛**
  - 描述：五条线共用 AGENTS §2.3 七门槛，不另立低标准。
  - 方案：双架构构建、clippy/fmt、`bash ci/audit.sh full`、host-tests、kernel-host、rustdoc、QEMU/P-62 按风险执行；文档路径与 ABI 边界锁同步。
  - 状态：[]

- **R 线验收**
  - 描述：不以 `INFO=0` 为目标；以“分档闭环 + 无新增 HIGH + B-6 对账”验收。
  - 方案：每批记录 `INFO` 变化与 `R-A/R-B` 关闭数；`R-C/R-D` 保留项必须有责任面与触发条件；`R-E` 必须真删或替换。
  - 状态：[]

- **回滚**
  - 描述：每批一个可独立回滚的提交；实验路径默认关闭。
  - 方案：SG 默认关闭，启用即强制；FG 用 `feature = "freg"` 门控，关闭回旧路径；EGFS v2 用格式版本与挂载选项隔离，v1 只读不原地改写。
  - 状态：[]

## 与 0.1 的关系

- **DP-7 不变**
  - 描述：0.1 的出口仍是 DP-0..DP-7 全部 `[X]`、发布证据全绿；本册不把 SGEG/FREG/EGFS 或 344 项整体接线加入 0.1 出口。
  - 方案：0.1 是否发版、何时打标签仍由用户明确决定；AI 不自行打标签或推送标签。
  - 状态：[X]

- **若要前移**
  - 描述：如果用户要求“这些做完才发 0.1”，那就是 0.1 范围变更，不是本册的默认执行。
  - 方案：先改 `v0.1-scope-register.md` 与 `v0.1-deep-polish.md` 的出口定义，重估 DP-7 证据，再按本册 Wave 0/1 前移；不静默扩大发布面。
  - 状态：[]

## 首批动作

- **F-1：R0 分档**
  - 描述：只做 344 项的消费者分档，输出 `r-wiring-batches.md`；不改代码。
  - 方案：以 `dp4-zero-ref-disposition.md` 的逐项表 + 当前审计 JSON 为输入；每项给出 `R-A..R-E` 与批次号。
  - 状态：[]

- **F-2：SG-0 基线**
  - 描述：盘清 32 条 `SYS_SGEG_*`、45 处 dispatch 引用、`open_by_handle_at` 绕过与六个判定点；不改代码。
  - 方案：输出出口清单与删除清单，作为 SG-1/SG-5 的输入。
  - 状态：[]

- **F-3：EG-0/EG-1**
  - 描述：先补 E0 基线证据，再开 E1 核心去耦；E1 不做行为变更。
  - 方案：`portable/` + `MemVdev`/`FileVdev` + `egfs_core_mount_test`；与 LC-1 并行。
  - 状态：[]

- **F-4：FG-0**
  - 描述：把 FREG S1–S6、proc 快照 pin/refcount、pmm 同构复核落成可执行批次；不改代码。
  - 方案：以 `freg-design.md` 的迁移表与审计登记点为输入；先定 `feature = "freg"` 的默认关闭与回滚。
  - 状态：[]

- **F-5：LC-1-a**
  - 描述：真实 musl pthread 夹具与探针，作为第一条代码批次。
  - 方案：预编译 x86_64/aarch64 两份，记录来源/哈希；init 执行并打 `[COMPAT] MUSL PTHREAD PASS`；先 x86_64 后 aarch64。
  - 状态：[X]（2026-12-12 双架构 QEMU 与七门槛均绿；e2e 同时修正 x86_64 clone 栈对齐、aarch64 clone 参数顺序、x86_64 `mprotect` 零 PTE 假映射与内核写未驻留用户页四处兼容缺陷）

- **F-6：LC-1-b**
  - 描述：真实 musl dlopen 夹具与探针，承接 LC-1-a 的动态 musl 基线。
  - 方案：主程序与独立 `libdlprobe.so` 预编译双架构并记录哈希；共享对象固定 `/lib/libdlprobe.so`，只保留单级 libc `NEEDED`；init 执行并打 `[COMPAT] MUSL DLOPEN PASS`；多级 `NEEDED`/`RTLD_GLOBAL` 留给 LC-2。
  - 状态：[X]（双架构 QEMU 与七门槛均绿；实测 musl `dlclose` 为 no-op，重装载按真实语义断言 `probe_counter` 保持 12）

- **F-7：LC-1-c**
  - 描述：真实 busybox 七 applet 与独立动态 Lua 的组合路径，承接 LC-1-a/LC-1-b 的 musl 基线。
  - 方案：预编译双架构 busybox/Lua 并记录哈希；init 逐 applet `fork/exec`、输出落文件后做内容断言；每个程序独立打 `[COMPAT] APP <name> PASS`；修掉 getdents64 编号/ABI、stat errno、open mode、ramfs 容量与目录偏移语义。
  - 状态：[X]（双架构 QEMU LC-1-c 8/8、RC=0；七门槛全绿，详见 LC-1-c 详情）

- **F-8：LC-1-d**
  - 描述：musl 多级 `NEEDED` 链与 `LD_LIBRARY_PATH` 覆盖，承接 LC-1-c 的真实应用矩阵并闭合 LC-1。
  - 方案：双架构预编译主程序 + `libone.so` + `libtwo.so` 与同 SONAME 覆盖副本并记录哈希；默认库分放 `/lib` 与 `/usr/lib`，覆盖副本放 `/opt/lc1d/override`；init 两腿分别断言默认 101 与覆盖 202；QEMU 双架构 fail-closed；不改内核 loader。
  - 状态：[X]（双架构 QEMU 与七门槛均绿；宿主 ELF/门禁锁 `musl_chain_lc1d_test.rs` 2 例）

- **F-9：LC-2-a**
  - 描述：静态 glibc 双架构探针，隔离动态 loader 验证 TLS、`brk`、stdio 与 `getrandom` 路径。
  - 方案：预编译无 `PT_INTERP`/`PT_DYNAMIC` 的静态 ET_EXEC 并记录来源/哈希；init 以独立 `fork/exec` 判定退出码并打印 `[GLIBC] STATIC` 标记；QEMU 双架构 fail-closed；宿主测试锁定 ELF 形态与门禁接线；不改内核。
  - 状态：[X]（双架构 QEMU 与七门槛均绿；宿主 ELF/门禁锁 `glibc_static_lc2a_test.rs` 2 例）

- **F-10：RF 根文件系统 FHS 对齐立项**
  - 描述：登记 initramfs 与安装器的 FHS 差异，明确“测试根”与“产品根”分界；LC 线全部收口前只立项不改目录。
  - 方案：RF 排在 LC 线（LC-1..LC-3 及 LC 线验收）全部完成之后启动；届时先冻结目录清单，再在 A/B/C 目标布局中拍板；详见 [rootfs-fhs-alignment.md](./rootfs-fhs-alignment.md)。
  - 状态：[X]（RF-2 已按用户裁定采用 FHS 3.0 + `/boot/efi`；UB-5a 共享 `boot_manifest` 已落；RF-3..RF-5 已完成，UB-5b 已接 GPT/FAT32 ESP 与 fstab 源设备）

- **F-11：UB UEFI 原生引导与统一启动标准立项**
  - 描述：登记当前 x86_64 GRUB2 Multiboot2 ISO/OVMF+SeaBIOS 与 aarch64 QEMU `-kernel` 双路径，对照 EFI stub/UKI、BLS、GPT/ESP/DPS 与 aarch64 UEFI 的差距；先固化统一启动信息契约，不改代码。
  - 方案：详见 [uefi-boot-standardization.md](./uefi-boot-standardization.md)；UB-1 盘点契约、UB-2 由用户拍板 A/B 启动栈，UB-3..UB-6 分架构施工与接入门禁，且与 FHS RF 的 `/boot`/安装器边界联动。
  - 状态：[X]（已按用户决策 A 落地 UB-1..UB-4/UB-6：双架构 EFI stub + UKI、GPT/ESP/BLS 镜像与 OVMF/AAVMF 原生门禁；UB-5b 安装器写 ESP 已接存储栈；安装器 v2 已重写并经双架构 QEMU 自动安装验证；旧 x86_64 BIOS/UEFI+GRUB2 与 aarch64 QEMU `-kernel`/U-Boot extlinux 按用户裁定长期保留兼容）

- **F-12：aarch64 双场景固件启动立项**
  - 描述：aarch64 原生 UEFI 目前只验证 QEMU virt 模板；用户要求通用内核对嵌入式 UEFI 板（DTB）与 ARM 服务器（UEFI + ACPI）两种场景都覆盖。
  - 方案：详见 [aarch64-firmware-boot.md](./aarch64-firmware-boot.md)；A64F-1..A64F-6 分别处理外部板级 DTB/动态 FDT 回填、`/reserved-memory`、服务器 ACPI 引导、动态内存窗口与门禁；与 [boot-layout-longterm.md](./boot-layout-longterm.md) L2/L3 重定位衔接。
  - 状态：[X]（已立项；QEMU virt 模板保留为开发回归与显式调试回退，不作为真机通用性完成标准）
