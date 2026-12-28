# TLB 失效与内存管理 (MM) 根治修复工程

> 一句话说清为什么有这个计划：GFX-5 收尾暴露的 aarch64 两块 3 MiB dumb 映射 `munmap`
> 慢清理不是单点调参问题，而是「逐页 VMM 锁 + 逐页广播 TLBI + 逐页远程 shootdown」
> 与固定 ASID=0 / 全局在线核广播等 MM/TLB 结构性债务的集中体现；本工程按根因逐层
> 收敛，不用延长超时或缩小映射掩盖问题。

## 工程计划 TM: TLB 与 MM 根治修复

### 背景

- **暴露症状**
  - 描述：GFX-5 的 aarch64 QEMU 腿在探针退出前 `munmap` 两块 3 MiB dumb 映射时，清理阶段
    约数十秒（脚本曾给 150 s 收尾窗口）。一块 3 MiB = 768 个 4 KiB 页，两块共 1536 页；
    旧 `Vma::unmap_vma_pages` 逐页调用 `Aarch64Vmm::unmap_page_in_table`，每页重复取
    `VMM_LOCK`、执行 `dsb ishst; tlbi vaae1is; dsb ish; isb`、登记远程 shootdown、解锁后
    发布 TLB 代并发一轮 IPI。在 `-smp 2` QEMU TCG 下这是 1536 次逐页同步/广播/IPI。
  - 方案：TM-1 将 VMA 拆除与 `mprotect` 改为范围接口：整段一次 `VMM_LOCK`，按 2 MiB
    页表分片，先清页表项并把待释放帧暂存在栈内定长批次，完成该片范围 TLB 失效后再
    `frame_dec` 并入延迟链；整段只登记一次远程 shootdown。aarch64 小范围逐页
    `tlbi vaae1is` 但只做首尾一组屏障，超过阈值单条 `tlbi vmalle1is`；x86_64 本核
    `invlpg` 后单轮远程 IPI。
  - 状态：[X]（TM-1 已落地）
- **已知 TLB 与 MM 债务盘点**
  - 描述：除逐页拆除/改权限外，已登记的结构性债务包括：
    1. aarch64 固定 `ASID=0`，进程切换每次都 `tlbi vmalle1is` 全刷，且无法按目标
       地址空间做精确失效；
    2. `tlb_gen_publish_and_shoot` 向全部在线核广播，`deferred_free` 等待全部在线核
       `tlb_gen_min_online` 追平，未执行过目标 mm 的核也接收 IPI 并阻塞帧归还；
    3. 文件映射 `munmap` 的 `release_file_pages` 仍逐页注销 pcache 引用；
    4. `destroy_page_table` 整树扫描/回收仍为进程退出临界路径上的粗粒度操作；
    5. MM-02：`fork` 后 VMA 描述符共享，父/子任一侧 `munmap`/`mprotect` 影响双方，
       需要独立 `dup_mm` 语义（见 [unimplemented-unwired-register.md](./unimplemented-unwired-register.md) MM-02）。
  - 方案：本册作为统一台账，按 TM-0..TM-5 分阶段推进；每个阶段独立验收，不改写
    `docs/explain/` 中的内核机制边界。
  - 状态：[X]（已登记；TM-1..TM-5 全部已闭）
- **非缺陷边界：simpledrm 无 vblank**
  - 描述：simpledrm 固定模式后端没有扫描时序中断，`WAIT_VBLANK` 返回 `-EINVAL`
    是诚实能力上报，不是待修缺陷。
  - 方案：保持契约；用户态图形服务器用重绘定时器/帧时钟调度，后续接入带 vblank
    硬件中断的后端再提供真实事件，不伪造硬件 vblank。
  - 状态：[X]（边界冻结，不纳入修复）

### 目标

- **TM-0 立项与已知问题台账**
  - 描述：建立本计划册，冻结「内核只提供机制、诚实报告能力」和「不以超时/缩小映射
    绕过」的边界，登记全部 TLB/MM 已知债务与分阶段验收。
  - 方案：新增本册；同步 [progress-active-tasks.md](./progress-active-tasks.md) 与
    [unimplemented-unwired-register.md](./unimplemented-unwired-register.md) 的引用。
  - 状态：[X]
- **TM-1 范围拆除/范围改权限与范围 TLB 失效**
  - 描述：消除 aarch64 3 MiB×2 映射慢清理的根因，同时覆盖 VMA `munmap` 与 `mprotect`
    的逐页锁/逐页失效路径，双架构统一走范围接口。
  - 方案：见下方「待办」TM-1 详情；私有机制不新增 syscall/ABI。
  - 状态：[X]
- **TM-2 aarch64 ASID 分配与上下文切换 TLB 策略**
  - 描述：为每份用户页表根分配 ASID 并在 TTBR0 中携带；同 mm 切回/内核 KPTI 切换
    不做无条件全局 `tlbi vmalle1is`；ASID 占满时按代际全刷回收；范围/整 mm 失效优先
    使用 ASID 作用域指令（支持 TLB range 扩展时再启用范围指令）。
  - 方案：根页表与 ASID 表由 VMM 统一管理，`fork` COW 新根分配独立 ASID，`destroy`
    回收；先采用 8-bit ASID 降低复杂度，硬件能力检测保留 16-bit 升级路径；所有失效
    必须覆盖目标 ASID 而非当前 ASID，跨进程 `munmap` 不能误刷无关 mm.
  - 状态：[X]
- **TM-3 按 mm 活跃核集合的定向 shootdown 与延迟释放代际**
  - 描述：将当前「向全部在线核发 IPI / 等待全部在线核追平」改为按 mm 的活跃 CPU
    集合定向通知与追平；未运行过目标 mm 的核不接收 IPI、不阻塞 `deferred_free` 归还。
  - 方案：在页表切换处维护每 mm 活跃核 bitmask（CPU 上线与进程迁移同步；当前内核无
    CPU 下线路径，未来下线需注销活跃位），shootdown 目标与延迟释放最小代际判据都改为
    该集合；保留代发布与 fail-closed 链遍历上界，不引入 ACK 等待；补 SMP=2 迁移与
    空闲核负控制。
  - 状态：[X]
- **TM-4 文件映射拆除与整表销毁批量化**
  - 描述：`release_file_pages` 逐页 pcache 注销改为按 VMA/区间批量；评估并优化
    `destroy_page_table` 的整树扫描/延迟结算，降低进程退出与共享缓冲销毁的锁持有时长。
  - 方案：先以真实大文件映射与进程退出压力测出耗时基线，再做批量接口；保持 pcache
    引用计数判据与延迟释放契约不变，不牺牲正确性换吞吐。
  - 状态：[X]
  - 详情：`PhysicalMemoryManager::frame_dec_batch` 在单次 PMM 锁内批量递减并按顺序
    紧凑返回归零帧，`release_data_frames_locked` 在持 `VMM_LOCK` 时对归零帧统一延迟释放；
    双架构 `destroy_page_table` / `destroy_l3_table` 每张 PT 收集至多 512 个用户 leaf 帧
    后走批处理（页表结构帧仍逐表释放，保持 VMM→PMM 锁序）。`pcache_release_range_for_va`
    每 512 页经新增的 `Vmm::get_physical_range_in_pml4` 一次批量翻译页表（兼容 2 MiB/1 GiB
    大页），逐页在单次桶锁内完成「PTE 帧匹配 + 注销」，每 64 页合并一次
    `flush_released_frames`；`release_file_pages` / `release_file_mappings` 均改走范围接口。
    新增内核用例 `mm::vmm::destroy_batches_leaf_frames` 与 `mm::pcache::release_range_for_va`。
    QEMU TCG 实测 256 页 pcache 注销（2026-12-28 最终复跑）：x86_64 `range=515,382`
    vs `single=1,125,054` cycles（-54.2%），aarch64 `range=702,687` vs `single=1,243,767`
    cycles（-43.5%）；520 页 `destroy_page_table` 改动后读数 x86_64 12,202,218 /
    aarch64 2,363,020 cycles（未伪造改动前基线，TCG 波动较大）；全部测试断言帧计数正确归零。
- **TM-5 MM-02：fork 后 VMA/地址空间描述符独立化**
  - 描述：落实 `dup_mm` 语义，使父/子进程的 VMA 列表与生命周期解耦，任一侧
    `munmap`/`mprotect`/退出不影响另一侧；与 COW 页表克隆和共享映射（`AnonShared`/
    文件映射）语义对齐。
  - 方案：承接 [unimplemented-unwired-register.md](./unimplemented-unwired-register.md)
    MM-02，单独拆 `MmStruct` 与 VMA 描述符，`fork` 增加引用/复制规则；验收覆盖父子
    独立 `munmap`、独立 `mprotect`、共享映射仍可见、COW 仍隔离、进程退出帧计数。
  - 状态：[X]
  - 详情：`MmStruct::dup_for_fork` 克隆 VMA 列表（`Vma` 布局独立、`Arc<AnonShared>` 仅加
    引用），复制 brk/stack/mmap_base/locked_vm/mlock 元数据，新对象 `ref_count = 1` 且
    `mm_cid_bits` 为空；`Process::fork_mm_from` 为子进程分配独立 `MmStruct` 与 per-mm
    `mm_cid`（分配失败回滚），fork 的 `inherit_parent_state` 改调该入口；`CLONE_VM`
    线程继续经 `Process::inherit_mm_from` 共享同一描述符并 `mm_retain`，exec 换表的
    所有权转移与 `Process::drop` 注销语义不变。宿主新增
    `vma::tests::dup_for_fork_copies_metadata_and_vma_list_independently`，内核新增
    `mm::vma_teardown::fork_mm_independent_descriptor`（父/子独立 munmap、mprotect、
    AnonShared 同对象、共享帧双 leaf 引用与退出归零、COW 只读隔离），并同步
    `mm_refcount_lifecycle_test.rs`、`a16_current_mm_task_source_test.rs` 与
    `scripts/mm_swap_points.json` 登记；`explain-address-space.md` 与
    `unimplemented-unwired-register.md` MM-02 已同步关闭。

### 非目标与后置边界

- **simpledrm 软件伪 vblank**
  - 描述：不在内核用定时器伪造硬件 vblank；内核只做机制与能力诚实上报。
  - 方案：若未来确有需要，由用户态图形服务器调度或由具备 vblank 中断的后端提供。
  - 状态：[~]
- **页表锁粒度拆分与无锁页表遍历**
  - 描述：本工程先把全局 `VMM_LOCK` 临界区从「每页一次」收敛为「每范围一次」；
    per-mm 页表锁/无锁遍历属于高并发扩展，不在本轮 correctness 修复内。
  - 方案：待 TM-3 定向失效落地、并发压测显示锁竞争后再立项。
  - 状态：[~]
- **GPU/驱动相关 TLB 与 IOMMU**
  - 描述：IOMMU/SMMU 与设备侧 TLB 失效不属于 CPU MM/TLB 工程范围。
  - 方案：图形/设备工程按需另立。
  - 状态：[~]

### 待办

- **TM-0：立项与基线**
  - 描述：完成工程立项、已知问题台账与边界冻结。
  - 方案：新增本册；关联进度表与 MM-02 登记；记录基线：`unmap_vma_pages` 逐页、
    `mprotect` 逐页、aarch64 清理窗口、ASID=0、全局在线核 shootdown。
  - 状态：[X]
- **TM-1：范围拆除/范围改权限与范围 TLB 失效**
  - 描述：修复 aarch64 3 MiB×2 映射 `munmap` 慢清理，并一并收口 `mprotect` 同类逐页路径。
  - 方案：
    1. 公共层 `RangeReleaseBatch`（`privileged/mm/mod.rs`）：单批至多 512 页的待释放
       数据帧 + 至多 3 张页表帧暂存区，先清页表项，本批范围 TLB 失效完成后统一
       `frame_dec` / `release_table_frame_locked` 入延迟链；禁止在 TLB 失效前写帧前 16
       字节延迟链节点。
    2. aarch64：`unmap_range_in_table` / `protect_range_in_table` 单次 `VMM_LOCK`，按
       2 MiB 分片；每片先清/改页表项并暂存帧，再执行范围失效。小范围（≤32 页）
       逐页 `tlbi vaae1is` 且仅一次 `dsb ishst` + 一次 `dsb ish; isb`；大范围单条
       `tlbi vmalle1is`。范围拆除清零后同步 KPTI EL1 视图镜像，延迟释放保持原契约。
    3. x86_64：`unmap_range_in_table` / `protect_range_in_table` 单次 `VMM_LOCK`，按
       2 MiB 分片；本核逐页 `invlpg` 后统一入延迟链，整段只登记一次远程 shootdown
       （旧路径每页发布代 + IPI）。
    4. VMA `unmap_vma_pages` 与 `mprotect` 改走范围接口；单页 `unmap_page_in_table` /
       `protect_page_in_table` 保留为兼容入口并委托范围实现，防止双路径漂移。
  - 状态：[X]
  - 详情：已落地公共范围批次与双架构范围接口；同步更新宿主契约测试（x86_64 直接表帧
    释放入口剩 destroy 4 处，unmap 3 处经 `RangeReleaseBatch`）；新增内核运行期测试
    `mm::vma_teardown::range_unmap_spans_2mb_boundary` 与
    `range_protect_spans_2mb_boundary`，覆盖跨 2 MiB 边界的 8 页拆除/改权限往返、
    PTE 清零、帧计数与物理帧不变。验证读数见收口轮记录；aarch64 GFX-5 QEMU 腿从
    约 40 s 清理窗口降到整脚本约 8.2 s，日志中进程退出只出现每范围一次 shootdown。
- **TM-2：aarch64 ASID 与上下文切换**
  - 描述：消除固定 ASID=0 导致的全量 TLB 刷新与粗粒度失效。
  - 方案：ASID 分配表/回收/代际 rollover、TTBR0 携带 ASID、切换免全刷、范围与整 mm
    失效按目标 ASID 选择指令、ASID 复用前全局失效；测试覆盖多进程切换隔离、ASID
    回绕与跨进程拆除。
  - 状态：[X]
  - 详情：已落地 `privileged/mm/asid_aarch64.rs` ASID 注册表与 rollover（`ASID_OWNERS[256]`、
    `ACTIVE_ROOTS/ACTIVE_ASIDS[MAX_CPUS]`、`GENERATION`、独立 `ASID_LOCK`，锁序
    `VMM_LOCK`→`ASID_LOCK`；用户池 `1..=254`，`255` 保留给 KPTI trampoline TTBR1，内核/
    空根 `ASID=0`；常量含 `ASID_SHIFT=48`、`ASID_TAG_MASK`、`TTBR_BADDR_MASK`、
    `TRAMP_ASID`，16-bit 升级保留为改本模块并置 `TCR.AS=1`）。`TCR_EL1.A1=1` 使 TTBR1 用
    自身 ASID、TTBR0 用 `TTBR0_EL1[55:48]`；`register_root` 同根幂等，空闲槽分配前
    `flush_asid(asid)`，表满 `rollover_locked`（全局失效→清表→保留活跃根→递增代际），
    `unregister_root` 对仍活跃根 fail-closed 保留槽位。作用域失效 `flush_asid` 用
    `tlbi aside1is`、`flush_page_asid` 用 `tlbi vae1is`，未登记根退回 `vaae1is`/`vmalle1is`。
    KPTI 每核槽保存完整 TTBR0（`PA|ASID`），`tramp_ttbr1` 保存 trampoline 根|ASID255，
    `kernel_ttbr0` 为裸地址；异常入口/退出与 `context_switch_asm` 内核续跑路径删除无条件
    `tlbi vmalle1is`，仅在 TTBR0 值变化时写 TTBR0；入口精化 EL1 视图先剥离 ASID 再按高别名
    读视图根并回填同一 ASID。`prepare_aarch64_switch` 接线调度正常/单向两条切换路径，内核
    线程/idle 清本核活跃根，用户进程激活本核 ASID 并写 `@136`/`@104`；syscall 保存与 fork
    子上下文保存完整 TTBR0/视图根；`create_user_page_table`/`clone_user_page_table`/COW 子根
    发布前登记 ASID（失败回滚页表树），COW 父表刷新按父 ASID 定向失效，`destroy_page_table`
    先按根 ASID 失效再注销。新增 aarch64 内核测试 `mm::asid_aarch64::{allocation_isolation,
    cow_child_independent,rollover_preserves_active}`，覆盖两根不同非零 ASID、TTBR0/EL1 视图
    同 ASID、销毁一根不影响另一根并释放槽位、fork COW 子根独立及父销毁后子根保持、强制
    rollover 保留活跃根并丢弃非活跃根后惰性重分配。
- **TM-3：按 mm 活跃核集合的定向 shootdown**
  - 描述：消除对无关在线核的 IPI 与延迟释放等待。
  - 方案：per-mm `active_cpus` 位图、切换/迁移/CPU 上下线同步、定向 IPI 与按集合
    追平的最小代际；保留 fail-closed 链遍历上界，补 SMP 负控制测试。
  - 状态：[X]
  - 详情：新增 `privileged/smp/tlb_active.rs` 以页表根物理地址为身份维护 256 槽活跃根
    注册表（`0 → CLAIM_SENTINEL → root` 槽位协议，注销先清活跃位再写 0）与每根
    `CpuMask`（`[u64; 16]`，覆盖 1024 逻辑 CPU）；采用 Linux `mm_cpumask` 式保守集合：
    `scheduler.rs` 普通/单向切换与 `Arch::enter_user` 前调用 `mark_current_cpu_active`
    置位，切离不清，根销毁注销时清位；根注册在双架构 VMM 创建、legacy clone、COW 子根
    路径落地（aarch64 建 EL1 视图失败回滚同步注销），x86/COW/legacy 销毁在 mark 后注销。
    `mark_remote_shootdown_for_root(root)` 以 `fence(SeqCst)` 配对切换侧置位并快照该根
    位图，根未注册时 fail-closed 回退 `online_cpu_mask()`。`smp/mod.rs` 新增 `CpuMask`、
    `online_cpu_mask()`、`tlb_gen_min_for_mask()`（空集合返回 `u64::MAX`，离线/越界返回 0
    fail-closed）与 `tlb_gen_publish_and_shoot_targets()`（仅向位图内在线核发 IPI）；
    `deferred_free::release_tail` 累积本 VMM 临界区目标集合、剔除本核，空集合不发布新代
    也不发 IPI，非空才发布代并定向 shootdown。`ReleaseEpoch { generation, targets }` 随
    VMM 解锁返回；延迟释放节点头部布局为 `[0,8)=next`、`[8,16)=gen<<1`、
    `[16,...)=每槽 63 位编码目标位图`（`LINK_MASK_LANES = ceil(MAX_CPUS/63)`，bit0=0
    区分空槽），结算时逐节点按自身目标集合与代际判定最小追平值，保留 `CHAIN_WALK_LIMIT =
    1<<20` 上界与代发布顺序，不引入 ACK 等待。COW pending ring 条目扩为
    `{pfn, generation, targets}`，同 pfn 合并取最大代际并并集目标集合；
    `frame_cow_arm_clear(addr, token, &epoch)` 按 epoch 入环，排空只清目标核已追平的
    条目；环溢出维持 COW=3 fail-closed 并告警，不做全量清标。CPU 上线 `register_cpu`
    初始化 `CPU_TLB_GEN=当前代` 且活跃位为 0；当前仓库无 CPU 下线路径，未来若实装下线
    需同步清活跃位并重算目标（已登记边界）。测试：新增内核用例
    `mm::tlb_active::{root_registry,targeted_smp}`；由于 kernel_test 启动不拉起 AP，后者
    经 `kernel_test` 门控钩子在无第二核时登记逻辑 CPU（真实第二核在线则使用真实 AP）走通
    真实在线位与目标 IPI 计数路径，覆盖「仅本核活跃 ⇒ unmap 不增 shootdown 计数、不发布
    新代、admitted 立即可归还」「标记另一在线核 ⇒ 恰发 1 次 IPI、代 +1、对端未追平时
    `pending=true` 且不释放」「对端追平后释放锁排空 pending」「销毁根后注册表注销与清理代
    消费」；宿主契约测试更新 TM-3 API 形状并补旧全量 API 已退役断言，COW 延迟清标测试
    改用 `retarget_cow_pending_for_test` 做目标集合负控制；`cow_pending_ring` 单测覆盖同 pfn
    合并取最大代际与目标并集。验证读数见 [progress-active-tasks.md](./progress-active-tasks.md)
    顶部。
- **TM-4：文件映射拆除与整表销毁批量化**
  - 描述：收口 `release_file_pages` 逐页 pcache 注销与 `destroy_page_table` 粗粒度扫描。
  - 方案：按 VMA/区间批量注销 pcache 引用；销毁路径分段扫描与结算；先测基线再验收
    耗时与帧计数正确性。
  - 状态：[X]（落地细节与 TCG 读数见上文目标 TM-4 条目）
- **TM-5：MM-02 fork 后独立 VMA/MM 描述符**
  - 描述：解决父/子 VMA 共享导致独立 `munmap`/`mprotect` 互相影响。
  - 方案：承接 MM-02 登记，`dup_mm` 拆 VMA 列表与生命周期，与 COW 页表、共享映射
    对齐；验收父子独立拆除/改权限/退出。
  - 状态：[X]（落地细节见上文目标 TM-5 条目；MM-02 已关闭）

### 验证与收口判据

- **TM-1 验收**
  - 描述：`./ci/build.sh all` 双架构构建 + 宿主测试全绿；`make test-kernel-host`
    新老 MM 用例全绿；QEMU aarch64 GFX-5 子腿通过且清理不再依赖 150 s 窗口；
    `bash ci/audit.sh full` 通过，无新增 `✗`；rustdoc 双架构 exit 0。
  - 方案：记录门禁读数并在 [progress-active-tasks.md](./progress-active-tasks.md)
    回填；脚本注释同步说明范围失效后保留的收尾窗口仅为 QEMU 波动余量。
  - 状态：[X]（本轮收口读数回填于进度表顶部）
- **TM-2 验收**
  - 描述：双架构构建、宿主/内核宿主测试、双架构 rustdoc 全绿；aarch64 内核测试新增
    ASID 三用例通过；双架构 QEMU 启动与 aarch64 GFX-5 子腿通过且无耗时回归；`audit full`
    通过且无新增 `✗`。
  - 方案：以实际门禁读数和 QEMU 日志回填；aarch64 kernel_test 中当时既有的
    `mm::cow::private_file_mapping_keeps_pcache_on_cow`（按 x86 `PageFlags::WRITABLE`
    位判 aarch64 原始 PTE）与 `Proc::fork_cow_failure_rolls_back` 分配失败属基线问题，
    已由 [baseline-kernel-test-repair.md](./baseline-kernel-test-repair.md) 单独收口，
    不作为 TM-2 放行依据。
  - 状态：[X]（读数见 [progress-active-tasks.md](./progress-active-tasks.md) 顶部）
- **TM-3 验收**
  - 描述：双架构构建、宿主与内核宿主测试全绿；新增 `mm::tlb_active::{root_registry,
    targeted_smp}` 在 x86_64 与 aarch64 的 kernel_test QEMU 运行期实际 PASS；宿主契约
    测试锁住定向 API 与旧全量 API 退休；`audit full` 通过且无新增 `✗`；rustdoc 双架构
    exit 0；保留链遍历上界且无 ACK 等待。
  - 方案：以实际门禁读数与日志回填；`Proc::fork_cow_failure_rolls_back` 的分配失败
    及 aarch64 `private_file_mapping_keeps_pcache_on_cow` 的既有 PTE 位判定失败属基线
    测试问题（均非生产缺陷），已由
    [baseline-kernel-test-repair.md](./baseline-kernel-test-repair.md) 单独收口，不作为
    TM-3 放行依据。
  - 状态：[X]（读数见 [progress-active-tasks.md](./progress-active-tasks.md) 顶部）
- **TM-4 验收**
  - 描述：双架构构建、宿主/内核宿主/双架构 kernel_test QEMU 用例全绿；
    `release_file_pages` 与 `destroy_page_table` 走批量路径且不破坏 pcache 持有判据、
    延迟释放与 VMM→PMM 锁序；新增批量测试断言帧计数归零并记录 TCG 计时对照。
  - 方案：以实际门禁读数与日志回填；性能读数按 QEMU TCG 观测值记录，不将其当作物理机
    绝对值，也不以未采集的改动前 destroy 基线冒充前后对照。
  - 状态：[X]（读数见 [progress-active-tasks.md](./progress-active-tasks.md) 顶部）
- **TM-5 验收**
  - 描述：双架构构建、宿主/内核宿主/双架构 kernel_test QEMU 用例全绿；fork 子进程
    获得独立 `MmStruct`/VMA 描述符，父子独立 `munmap`/`mprotect` 互不影响，共享映射
    仍可见、COW 仍隔离、退出帧计数归零；`CLONE_VM` 仍共享同一描述符。
  - 方案：以实际门禁读数与日志回填；宿主契约锁同步 fork/fork_mm_from 与
    `dup_for_fork` 形状，内核运行期用例在 x86_64 与 aarch64 均实跑 PASS。
  - 状态：[X]（读数见 [progress-active-tasks.md](./progress-active-tasks.md) 顶部）

### 变更记录

- TM-0/TM-1：立项并落地双架构范围 unmap/mprotect、范围 TLB 失效与延迟释放批次，
  修复 aarch64 3 MiB×2 dumb 映射慢清理；TM-2..TM-5 已登记待后续批次。
- TM-2：落地 aarch64 8-bit ASID 分配/回收/代际 rollover、TTBR0 ASID 携带与
  `TCR_EL1.A1`、KPTI/上下文切换去无条件全刷、作用域 ASID TLBI 与 COW 子根独立 ASID；
  新增 ASID 三内核用例并通过门禁与 QEMU 回归。
- TM-3：落地按页表根活跃 CPU 集合的定向 shootdown、定向延迟释放代际与 COW pending
  目标集合；补充 `targeted_smp`/`root_registry` 内核用例及宿主契约锁，保留 fail-closed
  链遍历上界且不引入 ACK 等待。收尾时原登记的基线测试问题转入
  [baseline-kernel-test-repair.md](./baseline-kernel-test-repair.md) 单独立项收口。
- TM-4/TM-5：落地 pcache 范围批量注销 + 页表批量翻译、双架构整表销毁 leaf 批处理；
  fork 改为复制独立 `MmStruct`/VMA 描述符（`dup_for_fork`/`fork_mm_from`），`CLONE_VM`
  保留共享 `inherit_mm_from`；新增双架构内核用例、宿主契约更新与 swap-point 登记，
  `MM-02` 关闭。收尾定位 x86_64 SMP QEMU 启动回归（用户栈 `Result` 返回槽在
  `0`/`0x1_0000_0001` 间变化）的根因不在 TLB/COW：TM-5 后 fork 子进程拥有独立 mm，
  per-mm 的 `mm_cid` 各自从 1 起算，`lc3_rseq_probe` 旧判据 `child_cid != parent_cid`
  误判失败并在主线程栈上留下未注销的 rseq 注册；后续函数复用该栈槽后，内核每次返回
  用户态按登记指针刷新 `cpu_pair(cpu)`（CPU0 为 0、CPU1 为 `0x1_0000_0001`）及扩展
  字段，覆盖了仍在使用的局部变量（`group-exit-status code=0/1` 亦由此产生）。已把
  探针判据改为只校验两侧 `mm_cid` 合法，并新增 `RseqGuard`（Drop 兜底注销）保证所有
  提前返回路径在栈帧失效前注销注册；复跑 QEMU 全里程碑通过（`[COMPAT] LC3 RSEQ PASS`、
  `[THREAD] PASS`）。
