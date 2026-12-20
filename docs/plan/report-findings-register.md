# 报告发现登记册（0.1 治理）

> **用途**：把 `docs/report` 下 70 份报告从“写完就躺着”变成“有承接、有状态、有复核 HEAD”。本册只登记“报告 → 发现 → 计划条目 → 状态”，不复制报告正文，不改写报告。
>
> **状态口径**：
> - `0.1 输入`：报告含需要 0.1 收尾处理的发现，承接 `v0.1-release-closure.md` 的 R1–R3。
> - `债务`：不阻塞 0.1 发布，但已登记为可审计债务，承接 R3。
> - `已闭环`：报告对应工程已收口，或发现已在后续提交中消除；保留为证据，不再施工。
> - `根因/观察`：报告解释已发生事件；仅保留观察项或触发式重开。
> - `后置`：报告指向整项目级/远期能力，0.1 不实装。
> - `历史/参考`：历史路径、预研或旁证；不作为当前施工项。
>
> **复核规则**：每行 `最后复核 HEAD` 必须随 0.1 候选版更新；超过一个发布节点未复核的报告标黄。报告中的路径/行号可能漂移，引用前先按 HEAD 复核。

**登记册快照**：2026-12-03，HEAD `eb2503ad`。初判按标题与已读报告分类，R4-1 逐份复核后修正。2026-12-08 补登记 6 份此前遗漏的报告（55 → 61），复核 HEAD `bc125225`；6 份均已在既有计划册中有承接，本次只补登记行与分诊归类，不改报告正文。2026-12-08 新增 G1 验收报告（61 → 62），复核 HEAD `b58242ac`；该报告只证明 G1 技术腿，R1-7 发布重跑仍待 R1-5。2026-12-08 新增 R1-6 门禁可信度复核报告（62 → 63），复核 HEAD `a2b26f47`；该报告收口「跳过即绿」通道，并给出发布证据模式。2026-12-08 新增 R1-5 panic 与安全边界复核报告（63 → 64），复核 HEAD `484a3ea6`；该报告给出 SEC-1/2/3/5/6 的施工与结构锁，并明确 F2 `privileged::proc::raw` 残余未封口，R1-5 记 `[~]`。2026-12-09 新增 G1 发布证据重跑报告（64 → 65），复核 HEAD `761353a9`；该报告把 R1-7 的发布证据重跑落到固定命令、探针哈希、镜像/串口日志与 QEMU 参数，G1 技术腿报告 62 仍保留。 2026-12-09 补 R4-2 首批 10 份提取矩阵（§4），复核 HEAD `8498bc4c`；矩阵只提取发现与承接，不改报告正文。2026-12-09 新增 `v0.1.0-retraction.md`（66 → 67），复核 HEAD `47f3b0a1`；`v0.1.0` 标签已撤回，发布说明 #66 降为历史/参考。2026-12-20 新增 `egfs-fuse-baseline.md`（67 → 68）与 `egfs-usb-acceptance.md`（68 → 69），复核 HEAD `209dad56`；分别承接 E5 性能基线与 E5.5 真实 USB 手工验收。 2026-12-20 新增 `audit-native-syscall-baseline.md`（69 → 70），复核 HEAD `38540319`；承接 `native-syscall-numbering-project.md` NS-0，登记两架构编号差异表、31 个 x86_64 遗留号替代映射与两处基线缺陷。

**R4-4 候选回扫（2026-12-09，HEAD `46c97d13`，当时 tag `v0.1.0-rc1`，该标签随后已撤回）**：65/65 报告文件存在、登记行唯一、标题与分诊类别一致；9 份 0.1 输入报告的承接条目均已在 R1 收口，债务/后置/历史类无新增可执行发现；发布说明 #66 为 R5-3 新增输出，不计入候选前 65 份回扫面。仓库命名空间路径扫描 6 处（4 个唯一：`tools/check_tcb.sh`、`docs/explain/freg-stack-design.md`、`scripts/audit_reverse_deps.py`、`scripts/audit_panic_surface.py`）指向已迁移/退役文件；报告正文只读，第 3/5/28/34 行标“路径漂移”，引用前按 HEAD 重定位。生成日志与外部 Linux/FreeBSD 路径不作当前态判据。

| # | 报告 | 主题 | 类型 | 可执行发现 | 承接 | 0.1 处置 | 最后复核 HEAD |
|---:|---|---|---|---|---|---|---|
| 1 | `aarch64-exception-interrupt-coverage-assessment.md` | aarch64 异常/中断覆盖 | 质量评估 | 是 | R4-1；aarch64 非门槛 | 后置 | `46c97d13` |
| 2 | `brk-shrink-and-constant-only-surface-assessment.md` | brk 收缩/常量面 | 0.1 审计 | 是 | R1-1、R1-4 | 0.1 输入 | `46c97d13` |
| 3 | `codebase-entropy-and-ai-maintenance-assessment.md` | 代码库熵/维护痕迹 | 债务评估 | 是 | R3-1、R3-2、R3-3 | 债务 | `46c97d13`（路径漂移） |
| 4 | `comment-promise-inventory.md` | 注释承诺/缺口 | 债务清单 | 是 | R3-1 | 债务 | `46c97d13` |
| 5 | `context-consistency-audit.md` | 上下文一致性 | 审计旁证 | 否 | R4-1 | 历史/参考 | `46c97d13`（路径漂移） |
| 6 | `d7-a1-glibc-aarch64.md` | D7 aarch64 glibc 载体 | 验收报告 | 否 | 无 | 已闭环 | `46c97d13` |
| 7 | `d7-c1-glibc-clone3.md` | D7 clone3 高级字段 | 验收报告 | 否 | 无 | 已闭环 | `46c97d13` |
| 8 | `d7-g0-glibc-true.md` | D7 最小动态 true | 验收报告 | 否 | 无 | 已闭环 | `46c97d13` |
| 9 | `d7-g1-glibc-hello.md` | D7 glibc 动态 hello | 验收报告 | 否 | 无 | 已闭环 | `46c97d13` |
| 10 | `d7-g1-rlimit-consistency.md` | D7 rlimit 口径 | 验收报告 | 否 | 无 | 已闭环 | `46c97d13` |
| 11 | `d7-g2-glibc-startup-syscalls.md` | D7 启动 syscall | 验收报告 | 否 | 无 | 已闭环 | `46c97d13` |
| 12 | `d7-g3-glibc-time-vdso.md` | D7 时间/VDSO | 验收报告 | 否 | 无 | 已闭环 | `46c97d13` |
| 13 | `d7-g4-glibc-pthread.md` | D7 pthread/clone3/TLS | 验收报告 | 否 | 无 | 已闭环 | `46c97d13` |
| 14 | `d7-l1-glibc-dlopen.md` | D7 dlopen 多共享对象 | 验收报告 | 否 | 无 | 已闭环 | `46c97d13` |
| 15 | `d7-p1-prlimit-capability.md` | D7 prlimit64 权限 | 验收报告 | 否 | 无 | 已闭环 | `46c97d13` |
| 16 | `d7-r1-rseq.md` | D7 rseq 注册/退出 | 验收报告 | 否 | 无 | 已闭环 | `46c97d13` |
| 17 | `d7-s1-set-tid-address.md` | D7 set_tid_address 清理 | 验收报告 | 否 | 无 | 已闭环 | `46c97d13` |
| 18 | `d7-t1-rtc-epoch.md` | D7 RTC/墙钟 | 验收报告 | 否 | 无 | 已闭环 | `46c97d13` |
| 19 | `d7-v1-vdso-evaluation.md` | D7 VDSO 触发条件 | 预研/验收 | 否 | 无 | 已闭环 | `46c97d13` |
| 20 | `decision-d-preflight-audit.md` | 决策 D 预检 | 决策旁证 | 否 | 无 | 历史/参考 | `46c97d13` |
| 21 | `dispi-port-fallback-coverage-gap.md` | DIPI 端口回退覆盖 | 覆盖缺口 | 是 | R4-1；驱动后置 | 后置 | `46c97d13` |
| 22 | `driver-subsystem-coverage-assessment.md` | 驱动子系统覆盖 | 质量评估 | 是 | R4-1、R3-2 | 债务 | `46c97d13` |
| 23 | `egdf-driver-framework-assessment.md` | EGDF 驱动框架 | 质量评估 | 是 | R4-1、R3-3 | 后置 | `46c97d13` |
| 24 | `egfs-persistent-fs-assessment.md` | EGFS 持久化 | 质量评估 | 是 | R2-3；EGFS 后置 | 后置 | `46c97d13` |
| 25 | `elf-load-read-survey.md` | ELF 装载读入对标 | 预研/参考 | 否 | 无 | 已闭环 | `46c97d13` |
| 26 | `fake-success-syscall-assessment.md` | 假成功 syscall | 0.1 审计 | 是 | R1-4 | 0.1 输入 | `46c97d13` |
| 27 | `filesystem-subsystem-quality-assessment.md` | 文件系统质量 | 质量评估 | 是 | R4-1、R3-2 | 债务 | `46c97d13` |
| 28 | `framekernel-paradigm-validation.md` | Framekernel 范式验证 | 验收/架构 | 否 | 无 | 已闭环 | `46c97d13`（路径漂移） |
| 29 | `gicv3-rt002-rootcause-and-index-model.md` | RT-002 根因/索引模型 | 根因报告 | 是 | RT-002 观察；aarch64 非门槛 | 根因/观察 | `46c97d13` |
| 30 | `hardcoded-capacity-limits-assessment.md` | 硬编码容量上限 | 债务评估 | 是 | R3-5 | 债务 | `46c97d13` |
| 31 | `in-kernel-service-placement-assessment.md` | 内核内服务放置 | 架构评估 | 是 | R4-1 | 后置 | `46c97d13` |
| 32 | `k08-headroom.md` | K-08 余量基线 | 验收报告 | 否 | 无 | 已闭环 | `46c97d13` |
| 33 | `k4-p8-root-cause.md` | K-4/P8 RIP=0 根因 | 根因报告 | 是 | R2-1 归档 | 历史/参考 | `46c97d13` |
| 34 | `kernel-0.1-milestone.md` | 0.1 里程碑审计 | 0.1 基线 | 是 | R1-1 | 0.1 输入（已复核） | `46c97d13`（路径漂移） |
| 35 | `mm-frame-ownership-verification.md` | mm 帧所有权 | 验收报告 | 否 | 无 | 已闭环 | `46c97d13` |
| 36 | `mm-m4-wasmi.md` | mm M4 wasmi | 验收报告 | 否 | 无 | 已闭环 | `46c97d13` |
| 37 | `mm-vmm-quality-assessment.md` | mm/VMM 质量 | 质量评估 | 是 | R1-3、R4-1 | 0.1 输入 | `46c97d13` |
| 38 | `net-e2e-offcore-dequeue-window.md` | 网络 e2e offcore 窗口 | 根因报告 | 否 | 无 | 已闭环 | `46c97d13` |
| 39 | `net-e2e-tcp-echo-flakiness-diagnosis.md` | TCP echo 抖动诊断 | 根因/观察 | 是 | P-80 观察 | 根因/观察 | `46c97d13` |
| 40 | `network-stack-smoltcp-coverage.md` | smoltcp 覆盖 | 质量评估 | 是 | R4-1、R1-5 | 后置 | `46c97d13` |
| 41 | `p27-e2e-flake-forensic-report.md` | P27 e2e 抖动取证 | 根因报告 | 否 | 无 | 已闭环 | `46c97d13` |
| 42 | `p28-mode-x-freeze-verdict.md` | P28 mode-X 冻结判定 | 根因报告 | 否 | 无 | 已闭环 | `46c97d13` |
| 43 | `p29-scheduler-ex-smp-livelock-route-c.md` | P29 调度器活锁 | 根因报告 | 否 | 无 | 已闭环 | `46c97d13` |
| 44 | `p30-boot-freeze-rootcause-diagnosis.md` | P30 启动冻结根因 | 根因报告 | 否 | 无 | 已闭环 | `46c97d13` |
| 45 | `panic-reachability-assessment.md` | panic 可达面 | 0.1 审计 | 是 | R1-5 | 0.1 输入 | `46c97d13` |
| 46 | `phantom-mount-assessment.md` | 幻影挂载 | 0.1 审计 | 是 | R1-4 | 0.1 输入 | `46c97d13` |
| 47 | `simplified-implementations-stability-assessment.md` | 简化实现稳定性 | 债务评估 | 是 | R1-5、R3-1 | 0.1 输入 | `46c97d13` |
| 48 | `smp-implementation-assessment.md` | SMP 实现评估 | 质量评估 | 是 | aarch64 非门槛 | 后置 | `46c97d13` |
| 49 | `subsystem-gap-deep-audit.md` | 子系统缺口深审 | 0.1 审计 | 是 | R1-1 | 0.1 输入 | `46c97d13` |
| 50 | `subsystem-wiring-coverage-assessment.md` | 子系统接线覆盖 | 债务评估 | 是 | R3-2 | 债务 | `46c97d13` |
| 51 | `t7-external-musl-hello.md` | T7 外部 musl | 验收报告 | 否 | 无 | 已闭环 | `46c97d13` |
| 52 | `third-party-library-selection-assessment.md` | 第三方库选型 | 预研/远期 | 否 | 无 | 后置 | `46c97d13` |
| 53 | `trouble-ble-host-adoption-roadmap.md` | Trouble BLE 路线 | 路线图 | 否 | 无 | 后置 | `46c97d13` |
| 54 | `usb-host-device-side-roadmap.md` | USB 主机/设备路线 | 路线图 | 否 | 无 | 后置 | `46c97d13` |
| 55 | `zero-ref-pub-fn-disposition-verdict.md` | 零引用公开面处置 | 债务裁决 | 是 | R3-2 | 债务 | `46c97d13` |
| 56 | `block-system-bench.md` | 块层/EGFS 系统基准 | 系统基准 | 是 | `block-scheduling-engineering.md` B-05 | 后置（QD 深队列与真机读数不在 0.1） | `46c97d13` |
| 57 | `framekernel-conformance-assessment.md` | 与 Asterinas 定义对照 | 架构评估 | 是 | `v0.1-claim-ledger.md` 第 14 条（表述层）；工程层 5 条架构成 `framekernel-paradigm-enforcement.md` 范围 | 0.1 输入（仅表述层） | `46c97d13` |
| 58 | `privileged-boundary-baseline.md` | 边界重审基线快照 | 基线快照 | 否 | `privileged-boundary-reaudit.md` P-01/P-02/P-03 | 债务 | `46c97d13` |
| 59 | `privileged-boundary-pilot-p05.md` | netfilter/route 下沉试点 | 试点报告 | 是 | `privileged-boundary-reaudit.md` P-05（TCB 57.9%，删 509 行） | 债务 | `46c97d13` |
| 60 | `privileged-boundary-pilot-p06.md` | e1000 边界试点 | 试点报告 | 否 | `privileged-boundary-reaudit.md` P-06（判 `SPLIT`，代码已符合、无需再改） | 债务 | `46c97d13` |
| 61 | `privileged-boundary-audit.md` | privileged 320 文件逐文件判决 | 边界评估 | 是 | `privileged-boundary-reaudit.md` P-08；承接 `DEFER` 8 / `SPLIT` 3 与 D 类字段级矩阵（计划唯一未完成项） | 债务 | `46c97d13` |
| 62 | `g1-external-static-musl.md` | G1 外部静态 musl 闭环 | 验收报告 | 否 | R1-7（G1 技术腿；发布重跑待 R1-6） | 已闭环 | `46c97d13` |
| 63 | `m0-gate-credibility-audit.md` | M0 门禁可信度复核 | 审计报告 | 是 | R1-6（`AUDIT_RELEASE` 发布证据模式、QEMU 退出码单源、冷构建口径） | 已闭环 | `46c97d13` |
| 64 | `r1-5-panic-safety-boundary.md` | R1-5 panic 与安全边界复核 | 0.1 审计 | 是 | R1-5（SEC-1/2/3/5/6 收口；SEC-4 I6 降级；F2 raw 残余） | 0.1 输入（`[~]`） | `46c97d13` |
| 65 | `g1-external-static-musl-release-evidence.md` | G1 发布证据重跑（x86_64） | 验收报告 | 否 | R1-7（发布证据重跑；技术腿见报告 62） | 已闭环 | `46c97d13` |
| 66 | `v0.1-release-notes.md` | Edgine 0.1 发布说明（`v0.1.0`，已撤回） | 发布说明 | 否 | R5-3；DP-0 | 历史/参考（已撤回） | `46c97d13` |
| 67 | `v0.1.0-retraction.md` | v0.1.0 发布撤回记录 | 发布说明 | 否 | DP-0 | 0.1 输出（已撤回） | `47f3b0a1` |
| 68 | `egfs-fuse-baseline.md` | EGFS FUSE 适配器性能基线 | 性能基线 | 否 | `egfs-portability-project.md` E5 | 已闭环（仅记录，不作第一波门槛） | `6e01c9b3` |
| 69 | `egfs-usb-acceptance.md` | EGFS 真实 USB 块设备验收 | 验收报告 | 否 | `egfs-portability-project.md` E5.5 | 已闭环（手工门禁，不进 CI） | `209dad56` |
| 70 | `audit-native-syscall-baseline.md` | 架构原生 syscall 编号基线审计 | 基线审计 | 是 | `native-syscall-numbering-project.md` NS-0；两处缺陷与 31 个遗留号迁移面由 NS-1..NS-5 承接 | 已闭环（NS-0 基线） | `38540319` |

---

## 分诊后的动作

### A. 0.1 输入（9 份）

`kernel-0.1-milestone`、`subsystem-gap-deep-audit`、`fake-success-syscall-assessment`、`panic-reachability-assessment`、`phantom-mount-assessment`、`simplified-implementations-stability-assessment`、`mm-vmm-quality-assessment`、`brk-shrink-and-constant-only-surface-assessment`、`framekernel-conformance-assessment`。

这 9 份进入 R4-2，逐条提取为 R1 的施工条目；提取时必须写“报告锚点 + HEAD 复核结论”，不能直接抄报告标题当条目。`framekernel-conformance-assessment` 只取表述层（宣称口径），其工程层 5 条属架构级重构，不随 0.1 施工。

### B. 债务（11 份）

`codebase-entropy-and-ai-maintenance-assessment`、`comment-promise-inventory`、`hardcoded-capacity-limits-assessment`、`subsystem-wiring-coverage-assessment`、`zero-ref-pub-fn-disposition-verdict`、`driver-subsystem-coverage-assessment`、`filesystem-subsystem-quality-assessment`、`privileged-boundary-baseline`、`privileged-boundary-pilot-p05`、`privileged-boundary-pilot-p06`、`privileged-boundary-audit`。

这 11 份进入 R3；其中驱动/FS 质量评估的发现若涉及 0.1 对外能力，先降级宣称，不在 0.1 内补全整个子系统。`privileged-boundary-*` 四份由 `privileged-boundary-reaudit.md` 直接承接，剩余工作是该计划唯一未完成项 —— D 类（Process / Namespace / Seccomp）字段级所有权矩阵。

### C. 已闭环（20 份）

D7 系列 14 份 + `t7` + `k08` + `mm-m4` + `mm-frame-ownership` + `elf-load-read-survey` + `framekernel`。保留为证据，不再开工；若后续报告引用其结论，必须注明快照 HEAD。

### D. 根因/观察（4 份）

`gicv3-rt002`、`net-e2e-tcp-echo-flakiness-diagnosis`、`k4-p8-root-cause`、`context-consistency-audit`。只保留观察项/历史归档；其中 RT-002 是 aarch64 非门槛，P-80 是 0.1 soak 观察项。

### E. 后置/参考（其余）

驱动、EGFS、SMP、aarch64 覆盖、第三方库、USB/BLE、DIPI、in-kernel service 等；0.1 不实装，但发布说明必须写“未宣称”。

---
## 4. R4-2 高优先级 findings 提取矩阵

> 口径：只提取“可执行发现”，不复制报告正文；每行给出报告锚点 → 承接条目 → 0.1 处置。首批 10 份见下表，余下报告仍按第 1–3 节分诊。新增债务条目不阻塞 0.1，但必须有来源锚点与触发条件。

| # | 报告与锚点 | 提取发现 | 承接 plan 条目 | 0.1 处置 |
|---:|---|---|---|---|
| 1 | `kernel-0.1-milestone.md` §一–§四 | G1/G2 判据、M0-1..M0-7 门槛、SEC-1..SEC-7、DLV-1..DLV-5 | `v0.1-v01-revalidation.md`（R1-1）、R1-4、R1-5、R1-6、R1-7 | 25 条 V01 已逐条复核（10 仍成立 / 7 部分成立 / 4 已失效 / 3 范围声明 / 1 未复核）；G1 发布证据已按 R1-7 重跑 |
| 2 | `subsystem-gap-deep-audit.md` §二–§三 | 幻影挂载、UNKFS 目录项丢映射、五条假成功臂、brk/futex/route 边界与并发暗桩 | `v0.1-v01-revalidation.md`（R1-1）、R1-4 | V01-DLV/SEC 条目按复核表分流；幻影挂载与假成功臂在 R1-4 收口；UNKFS DLV-2 已失效（路径不存在）；aarch64 功能不对等归 R2-4 后置 |
| 3 | `fake-success-syscall-assessment.md` §二 2.1–2.5、§三 | `select` 按 poll 语义、`newfstatat` 路径截成 fd、`getcpu` 不写出参、`get_mempolicy` 丢结果、`migrate_pages` 空操作 | R1-2、R1-4、N-0 | 2.1–2.3 已收口（select/pselect6 随 R1-2；newfstatat 在 D7 G0 已改为真实 stat；getcpu 已写 `*cpu`/`*node`）；2.4–2.5 按 N-0 fail-closed 返回 `ENOSYS`/`EINVAL` |
| 4 | `panic-reachability-assessment.md` §三 3.1–3.3、§五 | 入向 IPv4 分片 `unwrap`、socket 句柄 `expect/panic`、用户出参 panic、无 panic 门禁 | R1-5；`R4-2-D3` | SEC-2 以结构锁钉住前置不变量、SEC-3 改非 panic 句柄路径、release 开 `overflow-checks`；全量 AST 棘轮不在 0.1，0.1 不宣称“无 panic” |
| 5 | `phantom-mount-assessment.md` §二–§四、§八 | `mount(2)` 成功但未绑 `FileSystem`；Ext2/ExFAT 无注册点；devfs 挂载只在测试 | R1-4 | Ext2/ExFAT 已注册真实后端并走通用 `fs_mount`；无设备必须失败由 `phantom_mount_contract_test` 锁定；init 生产路径挂 devfs |
| 6 | `comment-promise-inventory.md` §二、§三–§七 | 142 条 `SIMPLIFIED` 三段缺失；承诺/缺口注释无机器索引；清单 A–E | R3-1 | `check_comment_promises.py` 建索引；138 条 / 55 行缺口入册；10 处高风险补第三段；61 条未三段冻结为基线，新增即红 |
| 7 | `codebase-entropy-and-ai-maintenance-assessment.md` §3.3、§4.2、§4.6 | 公开面零引用、模板化 SAFETY/陈旧路径、假装成功的错误处理 | R3-1、R3-2、R3-3、R3-5 | 零引用 INFO 395 项按 R3-2 保留/不删；注释索引与路径检查入 R3-1/R3-5；`let _ =` effectful 丢弃按 R3-3 基线冻结 |
| 8 | `hardcoded-capacity-limits-assessment.md` §二–§四、§八 | A 类文件名 `.min()` 静默截断；B 类 fd/mount/`/dev`/socket 容量过紧；C 类 4 组同名常量多值 | `R4-2-D1` | 0.1 不做批量扩容或常量重命名；发布说明不宣称“无限容量”；真实应用撞上截断/容量失败时按 D1 触发 |
| 9 | `simplified-implementations-stability-assessment.md` §二、§三、§五 | Page Cache 64 桶 × 16 条；Swap 4096 槽 + 256 项 LRU；无 DMA zone/IOMMU 前提 | R1-5；`R4-2-D2` | DMA/IOMMU 按 SEC-4 降级宣称；page cache 已按 `R4-2-D2` 触发条件由 LC-2-c 真实 Python 载荷触发扩容（128 桶 × 64 条 = 8192 页/32 MiB），swap 容量仍保持债务、不宣称性能容量 |
| 10 | `zero-ref-pub-fn-disposition-verdict.md` 读数基线、丙路线、裁定 | 442 项零引用 `pub fn` 是“已实现未接线”，不是可批量删除垃圾；降可见性不降 INFO，零引用 `pub(crate)` 触发 dead_code | R3-2 | 当前 INFO 395 / HIGH 0 / CRITICAL 0；四态结论为接线 0、保留 395、删除 0、降级 0；台账 446→395 且 matched 395 / stale 0 / missing 0 |

### 4.1 新增承接条目（不阻塞 0.1）

- **`R4-2-D1` 容量上限债务**：来源 `hardcoded-capacity-limits-assessment.md` §二 A 类 / §三 B 类 / §四 C 类。0.1 不做批量扩容、不统一重命名同名常量；验收只要求已宣称路径的容量失败闭合（`ENOSPC`/`EMFILE`/`ENAMETOOLONG` 不被静默吞掉）。触发：真实外部应用出现文件名静默截断、fd/挂载点/`/dev`/socket 容量失败，或 0.2 容量治理立项。 **状态**：债务（不阻塞 0.1，触发即立 0.2 条目）。
- **`R4-2-D2` 简化实现容量债务**：来源 `simplified-implementations-stability-assessment.md` §二 Page Cache 64 × 16、§三 Swap 4096 槽 + 256 项 LRU。page cache 部分已由 LC-2-c 的 `python3.13` 真实载荷触发（单文件约 6.6 MiB 加 loader/glibc/库超过旧 1024 页/4 MiB 几何，缺页返回 OOM），已按触发即立项口径扩容为 128 桶 × 64 条 = 8192 页/32 MiB 上限，并在 LC-2-c 双架构 QEMU 与宿主契约测试中锁定；swap 4096 槽 + 256 项 LRU 仍为债务，不宣称容量或性能，失败闭合语义保留。触发：swap 压力测试出现可复现容量失败或大文件/解压继续撞破 32 MiB page cache；届时按报告方案单独立项。 **状态**：page cache 部分已收口（LC-2-c）；swap 部分仍为债务（不阻塞 0.1，触发即立 0.2 条目）。
- **`R4-2-D3` panic 全量棘轮债务**：来源 `panic-reachability-assessment.md` §三、§五。R1-5 只收口 0.1 对外承诺相关的已识别路径（SEC-2 结构锁、SEC-3 非 panic 句柄、release `overflow-checks`）；报告要求的全量 AST 棘轮与“新增 panic 源即红”未在 0.1 落地，0.1 不宣称“无 panic”。触发：0.2 立项或出现新的用户态可达 panic；落地时必须带阳性样本，避免再出现“检查从未可能触发”的假绿腿。 **状态**：债务（不阻塞 0.1，触发即立 0.2 条目）。

## 维护规则

1. **新增报告必须先登记**：`docs/report` 新增文件后，在同一提交或下一个文档提交中补本册行；未登记报告不得作为计划依据。
2. **报告正文只读**：本册不修改报告；发现报告过期时，在本册写“复核结论”，不涂改原文。
3. **每条发现必须有承接**：承接可以是 `R1-*`、`R3-*`、`R2-*`、`无（已闭环）`、`后置`；不允许空白。
4. **每发布节点复核**：0.1 候选版、0.1.x、0.2 各复核一次；超过一个节点未复核标黄。
5. **不追求“每份报告都施工”**：`已闭环`/`后置`/`历史` 是合法终态；治理的目标是“没有无主发现”，不是“所有报告都变成待办”。
