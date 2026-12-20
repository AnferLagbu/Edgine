# 架构原生 syscall 编号工程计划

> 在 [EGFS 可移植性工程](./egfs-portability-project.md) 全部完成之后启动；保留共享一份 syscall 实现与分发，把双架构编号从「x86_64 canonical + 运行时翻译表」改为「每架构原生 Linux 编号 + 共享分发」。

## 工程计划 NS: 架构原生 syscall 编号与共享语义分发

### 背景

- **当前以 x86_64 编号为 canonical**
  - 描述：内核 `src/kernel/privileged/syscall/types.rs` 按 x86_64 Linux 编号定义 `SYS_*`；aarch64 入口在 `src/kernel/privileged/arch/aarch64/exception.rs` 调用 `edgine_abi::linux_syscall::aarch64_to_canonical`；用户库 `src/user/lib/src/sys.rs` 的 `abi_nr` 在 aarch64 调用 `canonical_to_aarch64`；双向映射与 `PRIVATE_LEGACY_BASE` 兜底集中在 `src/rust/edgine-abi/src/linux_syscall.rs`。
  - 方案：改为每架构各自暴露原生 Linux 编号，内核入口直接接收本架构原生号；共享分发源码只引用按目标架构选定的 `SYS_*` 常量，不再经过跨架构编号转换。
  - 状态：[X]

- **翻译表带来的结构性问题**
  - 描述：aarch64 一次调用在用户库和内核入口各经过一层编号翻译；共享分发被迫以 x86_64 编号思考；`seccomp`、域门控和审计看到的是翻译后的 canonical 编号，而不是 aarch64 用户实际发出的原生编号；aarch64 缺少的 `open/stat/poll/fork/dup2` 等被塞入 `PRIVATE_LEGACY_BASE + x86_nr` 伪私有段，不符合原生 Linux ABI 形态。
  - 方案：删除双向翻译表与伪私有 legacy 段；aarch64 用户库高层封装改用原生 `openat/newfstatat/ppoll/clone/dup3` 等，架构差异在薄适配层处理。
  - 状态：[X]

- **私有 syscall 保持跨架构同号**
  - 描述：EG/SGEG 私有 syscall 是项目自有 ABI，现有 `0x4000_0000 + offset` 在双架构一致并在 aarch64 入口原样透传；这套私有号不属于 Linux 公共编号，也不应随公共段改为按架构分表。
  - 方案：保留 `PRIVATE_BASE` 私有命名空间与现有 EG/SGEG 编号；`PRIVATE_LEGACY_BASE` 段在迁移完成后停用且编号不复用；私有号由双架构共享常量与共享私有分发处理。
  - 状态：[X]

### 目标

- **公共 syscall 使用各架构原生 Linux 编号**
  - 描述：x86_64 使用 x86_64 Linux UAPI 编号，aarch64 使用 aarch64 Linux UAPI 编号；`src/rust/edgine-abi/src/linux_syscall.rs` 的双向翻译函数不再存在。
  - 方案：在 `edgine-abi` 提供 `x86_64` 与 `aarch64` 各自的原生编号表，当前目标架构通过 `cfg(target_arch)` 选用；用户态与内核共享同一份目标架构编号常量。
  - 状态：[X]

- **共享一份 syscall 实现与分发**
  - 描述：`functions/syscall` 与 privileged 回退层保持单一源码，不复制两套 handler；两架构差异仅限编号表、`cfg` 门控的架构独有入口以及参数/结构体 ABI 适配。
  - 方案：共享 `match num { SYS_READ => ..., SYS_WRITE => ... }` 按目标架构编译为本架构原生号匹配；x86_64 独有遗留 syscall 分支用 `#[cfg(target_arch = "x86_64")]` 门控，aarch64 不定义对应编号。
  - 状态：[X]

- **私有号跨架构稳定**
  - 描述：EG/SGEG 私有 syscall 在 x86_64 与 aarch64 保持同一编号与同一语义，入口优先识别私有段并进入共享私有分发，不参与 Linux 公共编号表。
  - 方案：私有号单源保留在 `edgine-abi` 的共享私有模块；入口按 `PRIVATE_BASE..PRIVATE_END` 分流；已停用的 legacy 子段永久保留不复用。
  - 状态：[X]

- **seccomp 与观测面看到真实原生编号**
  - 描述：`seccomp_check`、域门控、退出 forensic 记录及后续审计扩展收到的编号等于用户寄存器中的原生号（私有号为跨架构私有号）。
  - 方案：入口不做 canonical 转换；补齐 aarch64 原生编号的 `seccomp`/域门控测试，确保原生规则与私有规则都按预期命中。
  - 状态：[X]

### 非目标

- **不新增或改变 syscall 语义**
  - 描述：本工程只改编号来源、入口、分发键与 ABI 适配边界；不借机实装新 syscall、不改变错误码或参数校验语义。
  - 方案：语义行为回归由现有双架构 musl/glibc/busybox/python QEMU 矩阵与 host 测试守住。
  - 状态：[X]

- **不做 32 位 compat/x32**
  - 描述：只覆盖当前 x86_64 与 aarch64 两个 64 位目标，不引入 32 位兼容编号空间。
  - 方案：保持现有目标矩阵；如未来新增架构，再按同一「原生编号表 + 共享分发」模式接入。
  - 状态：[X]

- **不把私有号并入 Linux 公共编号**
  - 描述：EG/SGEG 私有 ABI 继续独立于 Linux 公共号与各架构编号表。
  - 方案：私有段单源共享；若某能力最终标准化为 Linux 公共 syscall，按独立退役/迁移项处理，不在本工程顺带改号。
  - 状态：[X]

### 依赖与启动条件

- **硬前置：EGFS 工程全部完成**
  - 描述：本工程排在 [egfs-portability-project.md](./egfs-portability-project.md) 的 E0–E6（含 E1.5）全部收口之后启动；启动前必须确认 E4/E5/E6 均为 `[X]`、EGFS 出口条件全部满足且 `EG_SNAPSHOT_*` 已完成迁移/退役。EGFS 的 E0–E6 现已全部 `[X]`、`EG_SNAPSHOT_*` 零命中，本工程前置已解除，按约定保持排队并等待用户确认后执行 NS-0。
  - 方案：用户确认 EGFS 全部完成并授权启动后，先执行 NS-0 重新盘点基线；EGFS 施工期间如触及 syscall/私有号，继续沿用现状，不把本工程批次混入 EGFS 提交。
  - 状态：[X]

### 现状

- **编号与翻译面**
  - 描述：`edgine-abi::linux_syscall` 维护 0..999 的 x86↔aarch64 双向 `match` 与 `PRIVATE_LEGACY_BASE` 兜底；`src/user/lib/src/sys.rs` 在 aarch64 每个 syscall 门调用 `abi_nr`；`src/kernel/privileged/syscall/types.rs` 与 `src/kernel/functions/syscall/dispatch.rs` 以 x86_64 编号常量分发；`host-tests/tests/syscall_abi_boundary_test.rs` 锁定双向翻译与私有段边界。
  - 方案：NS-0 列出全部编号/翻译/用户库封装/ABI 测试引用面，作为后续批次改动清单；不保留旧表作为长期兼容层。
  - 状态：[X]

- **架构差异不止编号**
  - 描述：aarch64 没有 x86_64 的 `open/stat/poll/fork/dup2` 等遗留 syscall；`clone` 等调用还存在参数顺序差异；`stat` 等结构体布局按架构定义；`rt_sigreturn` 的原生号在 x86_64 为 15、aarch64 为 139。
  - 方案：NS-1/NS-2 建表时同步梳理「编号差异 + 参数/结构 ABI 差异」两类清单；编号用原生表，参数/结构差异留在架构适配层或既有 ABI 模块，不混入共享业务实现。
  - 状态：[X]

### 方案

- **目标分层形态**
  - 描述：`edgine-abi` 持有双架构原生 Linux 编号表与共享私有号表；内核入口直接把本架构原生号交给分发；共享分发按目标架构常量匹配并调用同一份实现；用户库直接发本架构原生号，高层 POSIX 封装负责把旧接口映射到本架构存在的原生 syscall。
  - 方案：保持单一 `functions` 实现源；架构独有 syscall arm 用 `cfg` 隔离；私有段先于公共段判定；不再维护 canonical 编号概念。
  - 状态：[X]

- **NS-0：基线与设计细节冻结**
  - 描述：在 EGFS 全部收口后重新盘点 `linux_syscall`、内核 `SYS_*` 常量、用户库 `sys.rs` 常量与 `abi_nr`、aarch64 入口翻译、`PRIVATE_LEGACY_BASE`、ABI 边界测试和相关文档；输出两架构编号差异表与 x86 遗留 → aarch64 原生替代映射表。
  - 方案：不改行为；确认共享分发采用「按目标架构编译期常量」路径，不新增运行时语义解码表；列出 `#[cfg(target_arch)]` 独有分支和参数 ABI 适配点；基线工作树与审计读数留档。基线报告见 [audit-native-syscall-baseline.md](../report/audit-native-syscall-baseline.md)。
  - 状态：[X]

- **NS-1：`edgine-abi` 拆分为双架构原生编号表**
  - 描述：将 `src/rust/edgine-abi/src/linux_syscall.rs` 拆成按架构组织的原生编号模块（`linux_syscall/x86_64.rs` 228 项、`linux_syscall/aarch64.rs` 197 项，补 `msync` 26/227）与共享私有号模块（`private.rs` 72 项）；双架构原始表都可在 host 测试直接校验，当前目标架构通过 `cfg` 导出可用常量。旧双向翻译函数移入 `compat` 过渡壳暂留，待 NS-2/NS-3 迁移调用点后删除（保证每包独立可构建）。
  - 方案：每架构常量对照 Linux UAPI 头文件核对并由 host 测试锁定关键编号；保留 `PRIVATE_BASE` / `PRIVATE_END` 与 EG/SGEG 私有号原值，`PRIVATE_LEGACY_BASE` 标记停用不再生成新映射；`syscall_abi_boundary_test.rs` 改为原生表与私有号跨架构同号测试（5 项全部通过）。
  - 状态：[X]

- **NS-2：内核入口与共享分发切换**
  - 描述：aarch64 `svc_handler` 直接使用 `frame.x8` 原生号；x86_64 入口继续使用原生 `rax`；`privileged/syscall/types.rs` 197 个双架构公共常量改为引用 `edgine-abi::linux_syscall` 目标架构原生表；`functions/syscall/dispatch.rs` 及 privileged 回退分支共享同一源码。为保持每包独立可运行，31 个 x86_64 独有遗留号在 aarch64 侧过渡期经 `compat::x86_legacy` 落入 legacy 段，待 NS-3 迁移旧用户库封装时一并 `cfg` 门控并删除。
  - 方案：私有段先分流到共享私有分发；`rt_sigreturn` 使用各架构原生常量（x86_64 15 / aarch64 139）；seccomp、域门控与观测点读取入口原始原生号；`compat` 翻译表补齐 `msync 26↔227`；同步 `thread_group_k07a_test`、`console_tty_job_control_test`、`mmap_msync_contract_test` 的源码锁断言。核验 `clone` 等参数顺序差异在既有架构适配层保持正确。
  - 状态：[X]

- **NS-3：aarch64 用户库去翻译与 legacy 封装迁移**
  - 描述：`src/user/lib/src/sys.rs` 删除 `abi_nr` 与所有 `canonical_to_aarch64` 调用，直接引用目标架构原生常量；对外 `open/stat/poll/fork/dup2/access/pipe/rename/mkdir/rmdir/unlink/getdents` 等高层封装在 aarch64 改为组合原生 `*at`/`ppoll`/`clone`/`dup3` 等 syscall。
  - 方案：为每个 legacy 封装列迁移对照与参数转换测试；x86_64 封装保持既有原生 syscall 路径；删除 `PRIVATE_LEGACY_BASE` 与相关 dispatch/测试；保证外部 musl/glibc 程序本就发原生号的行为不回归。
  - 状态：[X]

- **NS-4：观测面与负控制验收**
  - 描述：补 aarch64 原生号 `seccomp`/域门控命中测试、私有号双架构同号测试、原生号与错误号边界测试；对「误把 aarch64 原生号当 x86 号」构造负控制，确认共享分发不会串号。
  - 方案：host 测试验证双架构编号表与私有号表；内核单测覆盖原生号 `rt_sigreturn` 判定与分发关键臂；QEMU 双架构重复执行现有 musl/glibc/busybox/python 兼容矩阵与进程/文件/网络探针。
  - 状态：[X]

- **NS-5：清理、文档与收口**
  - 描述：全仓确认生产代码中旧翻译面（`canonical_to_aarch64`、`aarch64_to_canonical`、`abi_nr`、`PRIVATE_LEGACY_BASE` 及 `linux_syscall::compat` 模块）零引用（host 测试仅保留反向源码锁）；`edgine-abi::linux_syscall` 作为当前双架构原生公开表与共享私有表的唯一事实源保留，不再承担翻译职责；同步 `docs/explain/ref-naming.md` 现状文档、`linux-compat-maintenance.md` 编号口径与 `private-abi-retirement.md` 的 legacy/R5 边界；旧 `compat` 编号表模块与对应死测试已随 NS-3 删除。
  - 方案：按 AGENTS §2.3 跑齐七门槛（双架构构建、clippy/fmt、full 审计、host-tests、kernel-host、rustdoc、QEMU 双架构含兼容矩阵）；按工作包拆分可独立回滚提交。
  - 状态：[X]

### 待办

- **开工前置确认**
  - 描述：EGFS 可移植性工程已全部完成（E0–E6 均 `[X]`），前置已解除；用户已确认启动本工程，NS-0 已完成基线盘点。
  - 方案：NS-0 的差异表、遗留号替代表、架构适配点与基线读数已写入 [audit-native-syscall-baseline.md](../report/audit-native-syscall-baseline.md)，后续按工作包推进 NS-1..NS-5。
  - 状态：[X]

- **按工作包推进 NS-0..NS-5**
  - 描述：每一包单独验收与提交，不把编号切换、legacy 迁移和文档清理混成不可回滚的大提交。
  - 方案：每包完成后同步本册状态字段与相关 explain 文档；七门槛全绿才可转 `[X]`。
  - 状态：[X]

### 决策记录

- **DECISION-103：公共 syscall 采用架构原生编号，共享语义实现**
  - 描述：放弃「x86_64 canonical + 运行时双向翻译表」；采用每架构原生 Linux 编号 + 按目标架构编译的共享分发，不引入运行时跨架构翻译。
  - 方案：保持单一 `functions` 实现源，架构差异以 `cfg` 与薄 ABI 适配层处理；运行时翻译表整体退役。
  - 状态：[X]

- **DECISION-104：EG/SGEG 私有号保持跨架构同号**
  - 描述：私有 syscall 继续使用 `0x4000_0000 + offset` 共享编号空间与同一套私有分发；不跟随 Linux 公共编号分架构。
  - 方案：双架构共享私有号模块；`PRIVATE_LEGACY_BASE` 伪私有遗留段在 NS-3 后停用且编号不复用。
  - 状态：[X]

- **DECISION-105：本工程排在 EGFS 全部完成之后**
  - 描述：EGFS 的 E4 仍涉及 `EG_SNAPSHOT_*` 私有号迁移，且 EGFS 施工共享 syscall/ABI 面；先收口 EGFS 再统一改编号与 ABI 边界，避免两线交叉返工。
  - 方案：以 [egfs-portability-project.md](./egfs-portability-project.md) 出口条件全部满足为启动硬前置，用户确认后再执行 NS-0。
  - 状态：[X]

### 验收

- **编号与翻译退场**
  - 描述：生产源码中 `canonical_to_aarch64`、`aarch64_to_canonical`、`abi_nr`、`PRIVATE_LEGACY_BASE` 与旧 `linux_syscall::compat` 模块零引用（host 测试仅保留反向源码锁）；`edgine-abi::linux_syscall` 仅承载双架构原生 Linux 公共表与共享私有表；x86_64 与 aarch64 各自使用原生 Linux 公共编号表；EG/SGEG 私有号双架构同号且行为一致。
  - 方案：`rg` 生产面零命中 + host 双架构表测试 + 内核单测 + 双架构 QEMU 兼容矩阵通过。
  - 状态：[X]

- **七门槛收口**
  - 描述：`./ci/build.sh all`、`bash ci/audit.sh full`、`make test-host`、`make test-kernel-host`、`make -f Makefile.ci ci-rustdoc` 与 QEMU 双架构测试全部通过。
  - 方案：按 AGENTS §2.3 执行；新增锁点或公共 API 同步审计基线与文档。
  - 状态：[X]
