# 未实现与未接线记录册

> 这是跨子系统的统一登记册，不是 BPF 单册。每个子系统一个 `##` 节，条目编号用 `<子系统前缀>-NN`；`[]` = 未关闭，关闭必须同时给出代码、测试和文档契约三面证据。
>
> 当前已登记：**BPF**（B-01..B-17）、**MM**（MM-01、MM-02）。后续其他子系统的记录直接在本册末尾追加新节，不再另开单册。
>
> BPF 当前已完成 BPF-1 的 Linux `bpf(2)` UAPI 对齐与对象模型、BPF-2 的权限门与资源配额、BPF-3 的验证器完整化、BPF-4 的运行时预算与解释器基础：命令/枚举/attr/helper 编号进入 `edgine-abi::bpf` 单源，map/prog 对象持有真实进程 fd（`close`/`dup`/跨进程隔离），支持 Hash/Array map 与 `BPF_MAP_CREATE/LOOKUP/UPDATE/DELETE`、`BPF_PROG_LOAD`、`BPF_OBJ_GET_INFO_BY_FD` 最小命令子集；`bpf_syscall` 需 `SYSTEM_CAP_BPF`（未授权 `EPERM`），map 参数/内存预算与 Array key_width 校验、`ENOMEM` 分配失败传播已闭合；验证器已升级为 CFG 工作队列与保守状态合流（`LD_IMM64` 常量建模、`STX ATOMIC` 显式拒绝、ctx 只读、EXIT R0 标量校验、helper CALL 编码与 R1-R5 scratch 规则）；解释器具备 `BPF_MAX_EXEC_INSNS` 指令预算、SocketFilter 有界 `LD_ABS/IND` 读取（越界返回 0）、`KTIME_GET_NS` 基于系统 uptime 纳秒、`TRACE_PRINTK` 明确为返回 0 的 ftrace 标记；未支持类型/命令/字段 fail-closed。`BPF_OBJ_GET`/`BPF_OBJ_PIN` 与跨进程 fd passing 已排入 BPF-8（`[]`）。仍无 Per-CPU map 语义、程序挂载与执行闭环、verifier log。

## BPF

> **0.1 冻结（2026-12-09，R2-2）**：B-01..B-17 在 0.1 统一后置为 `[~]`，0.1 不启用、不宣称 BPF。唤醒条件：出现真实 BPF 用户态需求或安全审计要求时，先按「BPF 关闭顺序」决策 B-01（Linux ABI 对齐或私有 ABI），再逐项评估；在此之前不实装、不删除条目。
>
> **解冻与工程立项**：BPF 子系统完整化已重启并立项，施工编排见 [bpf-completion-project.md](./bpf-completion-project.md)（BPF-0..BPF-8）；用户已拍板 B-01 采用方案 A（Linux `bpf(2)` UAPI 对齐），BPF-0、BPF-1、BPF-2、BPF-3、BPF-4 已收口，B-01/B-04/B-05/B-09/B-10/B-11/B-12/B-13/B-14 关闭，B-15 基础语义已收口但仍为 `[~]`（helper 集按 prog type 在后续批次补全）；`BPF_OBJ_PIN`/`BPF_OBJ_GET` 与跨进程 fd passing 增列 BPF-8（`[]`），其余条目待后续批次逐项处理。

### 索引

| 编号 | 条目 | 类型 | 影响 |
| --- | --- | --- | --- |
| B-01 | ABI 常量与 Linux 不一致 | 未实现/决策缺口 | 兼容性陷阱 |
| B-02 | 程序挂载/执行命令未接线 | 未接线 | 加载后无法运行 |
| B-03 | 程序类型到挂载点未实现 | 未实现 | 三种 prog type 只有枚举 |
| B-04 | BPF FD 生命周期/所有权未接线 | 未接线 | 无 close/refcount/隔离 |
| B-05 | `sys_bpf` 权限门未接线 | 未接线 | 安全边界 |
| B-06 | Per-CPU map 退化为共享 map | 部分实现 | 正确性/并发语义 |
| B-07 | map update flags 被忽略 | 未实现 | 条件更新语义 |
| B-08 | `MapValuePtr` / lookup 指针语义缺失 | 未实现 | ABI 不完整 |
| B-09 | map 参数/内存配额校验不足 | 未实现 | 资源耗尽 |
| B-10 | 验证器路径不敏感 | 未实现 | 验证器完整性 |
| B-11 | 运行时无指令预算/循环上界 | 未实现 | CPU DoS |
| B-12 | `LD_IMM64` 与 ctx LD 校验混用 | 部分实现 | 合法常量被误拒 |
| B-13 | `LD_ABS/LD_IND` 包读取返回 0 | 未实现 | SocketFilter 不可用 |
| B-14 | `STX ATOMIC` 退化为普通 store | 未实现 | 并发语义 |
| B-15 | helper 集与语义不完整 | 部分实现 | 真实程序不兼容 |
| B-16 | JIT 未实现 | 未实现 | 仅解释执行 |
| B-17 | `BPF_PROG_LOAD` attr/日志未接线 | 未接线 | 可观测性 |

### 系统调用与 ABI

- **B-01 ABI 常量与 Linux 不一致**
  - 描述：**已关闭（方案 A，BPF-1）**。用户拍板方案 A：对齐 Linux `bpf(2)` UAPI。`edgine-abi::bpf` 单源导出 Linux 命令号 0..15、map 类型 1..6、prog 类型 1..5、helper 编号、`union bpf_attr` 字段偏移与最小 attr 长度、`BpfMapInfo`/`BpfProgInfo` 布局及编译期大小/偏移断言；`BpfMapType`/`BpfProgType` 枚举值与 Linux 对齐，`BpfMapType::is_supported()` 仅 Hash/Array 为真，未支持类型在 `map_create` 返回 `EOPNOTSUPP` 不再静默退化；`BpfProgType::from_u32` 拒绝未支持的 Linux 类型。
  - 方案：已按方案 A 实施；决策记录见 [bpf-completion-project.md](./bpf-completion-project.md) 的 `DECISION-BPF-01`。
  - 状态：[X]
  - 详情：ABI 单源见 [src/rust/edgine-abi/src/bpf.rs](../../src/rust/edgine-abi/src/bpf.rs)；枚举与对象模型见 [src/kernel/privileged/debug/ebpf.rs](../../src/kernel/privileged/debug/ebpf.rs)；attr 解析见 [src/kernel/functions/debug/ebpf.rs](../../src/kernel/functions/debug/ebpf.rs)；回归锁见 [host-tests/tests/bpf_uapi_abi_test.rs](../../host-tests/tests/bpf_uapi_abi_test.rs)。

- **B-02 程序挂载/执行命令未接线**
  - 描述：**未接线**。`sys_bpf` 已支持 0/1/2/3/5/15，仍没有 `BPF_PROG_ATTACH`、`BPF_PROG_DETACH`、`BPF_PROG_TEST_RUN`；`BPF_OBJ_PIN`/`BPF_OBJ_GET` 与跨进程 fd passing 已单独排入 BPF-8（不再混记于本项）；`BpfSubsystem::prog_run` 存在但全仓无调用者。结果：`BPF_PROG_LOAD` 只能拿到一个 fd，程序永远不会执行。
  - 方案：先做最小闭环：`BPF_PROG_TEST_RUN`（用户给 ctx，内核跑一次并回写 retval）或 `BPF_PROG_ATTACH` 到 SocketFilter；在挂载点/执行入口落地前，不要把 `prog_load` 标成“可用”。补正测试：加载→执行→返回值可见；负测试：未 attach 的程序不可被外部触发。
  - 状态：[~]
  - 触发条件：当出现真实 BPF 用户态需求或安全审计要求时，先按「BPF 关闭顺序」决策 B-01（Linux ABI 对齐或私有 ABI），再评估本项；0.1 不实装、不宣称。
  - 详情：`functions/debug/ebpf.rs` 的 `bpf_syscall` match 支持 `BPF_MAP_CREATE/LOOKUP/UPDATE/DELETE`、`BPF_PROG_LOAD`、`BPF_OBJ_GET_INFO_BY_FD`，其余列举命令（含 ATTACH/DETACH/TEST_RUN/OBJ_PIN/OBJ_GET）返回 `EOPNOTSUPP`；`prog_run` 只在 [src/kernel/privileged/debug/ebpf.rs](../../src/kernel/privileged/debug/ebpf.rs) 定义，无调用者；全仓无 `BPF_PROG_ATTACH` / `BPF_PROG_TEST_RUN` 实现。

- **B-03 程序类型到挂载点未实现**
  - 描述：**未实现**。枚举有 `SocketFilter` / `Kprobe` / `Tracepoint`，但没有 socket filter hook、kprobe 注册、tracepoint 注册；`prog_type` 不参与验证器的 ctx 布局校验，所有类型共用 `ctx_access_ok` 的 ±4096 静态窗口。
  - 方案：为每个类型定义 ctx ABI（SocketFilter 的最小 `__sk_buff` 字段、Kprobe 的 `pt_regs`、Tracepoint 的数据布局），验证器按类型校验偏移/宽度；挂载点单独实现并纳入 B-02 的执行闭环。若暂不做，verifier 应拒绝未实现的 prog type，而不是接受后无法使用。
  - 状态：[~]
  - 触发条件：当出现真实 BPF 用户态需求或安全审计要求时，先按「BPF 关闭顺序」决策 B-01（Linux ABI 对齐或私有 ABI），再评估本项；0.1 不实装、不宣称。
  - 详情：`BpfProgType::from_u32` 只做枚举转换；`verify_ldx` 的 ctx 检查固定为 `ctx_access_ok` ±4096 静态窗口（BPF-3 已把 `LD_IMM64` 与该检查分离）；全仓无 attach/kprobe/tracepoint 注册路径。

- **B-04 BPF FD 生命周期/所有权未接线**
  - 描述：**已关闭（方案 A，BPF-1）**。`BpfSubsystem` 已移除全局 `maps`/`progs` 与 `next_map_fd`/`next_prog_fd`，`map_create`/`prog_load` 返回 `Arc` 对象；functions 层以 `BpfMapFile`/`BpfProgFile` 经 `OpenFile` 安装到当前进程 fd 表，`close(2)` 释放对象引用，`dup` 共享同一对象，跨进程 fd 不可解析，失败路径回滚 `OpenFile` 槽位；对象带全局唯一 id/name/license 元数据并支持 `BPF_OBJ_GET_INFO_BY_FD`。`BPF_OBJ_GET`/`BPF_OBJ_PIN` 与跨进程 fd passing 仍未实现，已在命令入口按未支持命令 fail-closed 返回 `EOPNOTSUPP`，并已增列 BPF-8 跟踪，不属 fd 生命周期/隔离缺口。
  - 方案：接入进程 fd 表并补 `close`/引用计数/失败回滚/跨进程隔离测试；回归锁见 [host-tests/tests/bpf_uapi_abi_test.rs](../../host-tests/tests/bpf_uapi_abi_test.rs) 的 map/prog fd 生命周期、`dup`/`close`、跨进程隔离与 info 截断用例。
  - 状态：[X]
  - 详情：fd 安装/查找见 [src/kernel/functions/debug/ebpf.rs](../../src/kernel/functions/debug/ebpf.rs) 的 `install_bpf_file`/`lookup_bpf_map`/`lookup_bpf_prog`；对象模型见 [src/kernel/privileged/debug/ebpf.rs](../../src/kernel/privileged/debug/ebpf.rs)。

- **B-05 `sys_bpf` 权限门未接线**
  - 描述：**已关闭（BPF-2）**。新增 SYSTEM 域专用能力位 `SYSTEM_CAP_BPF`（bit11），`functions::debug::ebpf::bpf_syscall` 在初始化检查后、命令解析前调用 `current_has_bpf_capability()`；无此位统一返回 `EPERM`，bootstrap PWM 0 恒有。BPF 对象访问仍以当前进程 fd 表为准（跨进程 fd 不可解析，传递另见 BPF-8），不依赖 UID/root 或 `CAP_SYS_ADMIN` 越权复用。
  - 方案：已按专用能力位落地；回归锁 `bpf_uapi_abi_test.rs::bpf_syscall_requires_system_bpf_capability` 覆盖无能力 `EPERM`（权限门先于命令解析）、授予 `SYSTEM_CAP_BPF` 后放行、登出回 bootstrap PWM 0 放行，以及既有跨进程 fd 隔离用例。
  - 状态：[X]
  - 详情：能力定义见 [src/kernel/privileged/sgeg/capability.rs](../../src/kernel/privileged/sgeg/capability.rs) 与 `sgeg/mod.rs` re-export；入口门见 [src/kernel/functions/debug/ebpf.rs](../../src/kernel/functions/debug/ebpf.rs) 的 `current_has_bpf_capability`/`bpf_syscall`；决策记录 `DECISION-BPF-02`。

### Map 语义

- **B-06 Per-CPU map 类型退化为共享 map**
  - 描述：**部分实现/语义退化**。`BpfMapType::PerCpuHash/PerCpuArray` 被 `from_u32` 接受，但 `BpfMap::create` 分别落到 `Hash`/`Array`；没有 per-CPU value 数组、CPU 索引选择、并发无锁语义。用户态以为拿到 per-CPU map，实际是全局共享 map。
  - 方案：要么实现 per-CPU 存储（每 CPU 一份 value，lookup/update 按当前 CPU，必要时支持 all-CPU 聚合），要么在 `map_create` 直接拒绝 3/4，避免静默退化；若保留私有 ABI，文档明确“PerCpu* 暂等同共享 map”。补测试：两个 CPU 写同 key 互不覆盖（实现后）或 create 返回 EINVAL（拒绝后）。
  - 状态：[~]
  - 触发条件：当出现真实 BPF 用户态需求或安全审计要求时，先按「BPF 关闭顺序」决策 B-01（Linux ABI 对齐或私有 ABI），再评估本项；0.1 不实装、不宣称。
  - 详情：`BpfMap::create` 的 match 把 `PerCpuHash` 并入 `Hash`、`PerCpuArray` 并入 `Array`；全仓没有 per-CPU 分支，只有枚举与这处映射。

- **B-07 map update flags 被忽略**
  - 描述：**未实现**。`bpf_cmd_map_update_elem` 要求 attr ≥28 字节，但只读 `map_fd` / `key_ptr` / `value_ptr`，偏移 24 的 `flags` 从未使用；`BpfMap::update` 总是插入/替换。`BPF_NOEXIST` / `BPF_EXIST` / `BPF_ANY` 语义缺失。
  - 方案：解析 flags，按 `BPF_ANY`（默认）、`BPF_NOEXIST`（仅不存在时插入）、`BPF_EXIST`（仅存在时替换）实现条件更新；非法 flags 返回 `EINVAL`；补三种语义的正/负测试。
  - 状态：[~]
  - 触发条件：当出现真实 BPF 用户态需求或安全审计要求时，先按「BPF 关闭顺序」决策 B-01（Linux ABI 对齐或私有 ABI），再评估本项；0.1 不实装、不宣称。
  - 详情：`bpf_cmd_map_update_elem` 没有 `attr_u64(&buf, 24)`；`BpfMap::update` 的 Hash 分支只检查容量后 `insert`，Array 分支直接覆盖。

- **B-08 MapValuePtr / lookup 指针语义缺失**
  - 描述：**未实现（ABI 不完整）**。`MAP_LOOKUP_ELEM` 分配临时 `Vec<u8>`，调用 `BpfMap::lookup` 复制 value，然后返回 `u64::from(bool)`；临时 value 随即释放。验证器 `RegType` 只有 `NotInit` / `Scalar` / `StackPtr` / `CtxPtr`，helper R0 置标量；无法支持 `*(u64 *)(map_value + off)` 的 Linux 惯用写法。
  - 方案：当前保持 status-only（C 方案），不把状态码当指针，不用 `Scalar` 冒充 `MapValuePtr`。若需 Linux 语义，按 A 方案做稳定存储（`Arc<[u8]>` 或固定槽 slab）+ `MapValuePtr { map_id, size, generation }` + 验证器 map 元数据 + update/delete/free 失效规则；B 方案 scratch 仅限内部探针。关闭验收：类型面（不可与 `Scalar`/`StackPtr`/`CtxPtr` 互冒充）、生命周期面（update/delete/free/下一次 lookup 失效）、边界面（LDX/STX 与 helper 参数按 `value_size`）、负测试面（标量冒充、越界、失效后访问、map 释放后访问全部拒绝）。
  - 状态：[~]
  - 触发条件：当出现真实 BPF 用户态需求或安全审计要求时，先按「BPF 关闭顺序」决策 B-01（Linux ABI 对齐或私有 ABI），再评估本项；0.1 不实装、不宣称。
  - 详情：`BpfHelper::execute` 的 `MAP_LOOKUP_ELEM`；`BpfMap` 存储为 `BTreeMap<Vec<u8>, Vec<u8>>` / `Vec<Option<Vec<u8>>>`；`BpfVerifier::verify` 只接收 `BpfProg`，不接收 map 表。当前 status-only 路径本身不暴露指针，**不是已可利用漏洞**，但属于 ABI 不完整。

- **B-09 map 参数/内存配额校验不足**
  - 描述：**已关闭（BPF-2）**。定义 `BPF_MAX_KEY_SIZE=512`、`BPF_MAX_VALUE_SIZE=4096`、`BPF_MAX_ENTRIES=65536`、`BPF_MAX_MAP_BYTES=4 MiB` 与每 entry 保守元数据开销估算；`BpfMap::create_with_name` 零值/超单项上限/Array 非 1/2/4/8 key_size 返回 `EINVAL`，组合超内存预算返回 `ENOMEM`；Array 预分配改 `try_reserve_exact`，Hash/Array 键值副本、`bpf_copy_in`、lookup 临时 value 与 prog insns 分配全部走可失败路径并传播 `ENOMEM`，不 panic。`bpf_copy_in` 与 `update` 不再使用无界 `vec!`/`to_vec` 直接吞分配失败。
  - 方案：已按集中常量与可失败分配落地；回归锁 `bpf_uapi_abi_test.rs::map_create_enforces_parameter_and_memory_quotas` 覆盖 0、上限、上限+1、Array 非标准 key_size、4 MiB 预算 `ENOMEM` 与上限边界；内核单测 `map_params_enforce_bounds_and_array_key_width` 覆盖同一组边界与 unsupported 类型 `EOPNOTSUPP`。
  - 状态：[X]
  - 详情：实现见 [src/kernel/privileged/debug/ebpf.rs](../../src/kernel/privileged/debug/ebpf.rs) 的 `validate_map_params`/`estimate_map_bytes`/`BpfMap::create_with_name`/`BpfMap::update` 与 [src/kernel/functions/debug/ebpf.rs](../../src/kernel/functions/debug/ebpf.rs) 的 `alloc_zeroed_bytes`/`bpf_copy_in`；决策记录 `DECISION-BPF-02`。

### 验证器

- **B-10 验证器路径不敏感**
  - 描述：**已关闭（BPF-3）**。`StandardBpfVerifier::verify` 已改为 CFG 工作队列：直线程序保留零状态表快路径，含跳转/提前 EXIT 程序逐边传播 `RegState`，合流点经 `merge_reg` 取保守交集（任一路 `NotInit`、类型不一致或栈指针偏移不一致统一退化为 `NotInit`），拒绝合流后的未初始化使用；EXIT 强制 R0 为已初始化标量；静态回边预算与 `BPF_MAX_VERIFY_WORK_ITEMS = BPF_MAX_INSNS * 16` 限制分析资源；新增 `insn_cnt == insns.len()` 一致性检查。
  - 方案：已按 CFG 工作队列 + 保守合流落地；负测试覆盖 branch-uninit、StackPtr/CtxPtr provenance 冲突、工作预算超限与 EXIT R0 未初始化/指针返回，正测试覆盖双路同常量与同栈偏移合流。
  - 状态：[X]
  - 详情：实现见 [src/kernel/functions/debug/ebpf_verifier.rs](../../src/kernel/functions/debug/ebpf_verifier.rs) 的 `verify_cfg`/`merge_reg`/`collect_successors`/`verify_linear`；内联单测 50 例，宿主端到端回归见 `bpf_uapi_abi_test.rs::prog_load_verifier_cfg_ld64_and_atomic_contracts`。循环迭代预算仍归 B-11（BPF-4）。

- **B-11 运行时无指令预算/循环上界**
  - 描述：**已关闭（BPF-4）**。解释器 `BpfInterpreter::run` / `run_with_budget` 对每条实际执行指令累计燃料，默认预算 `BPF_MAX_EXEC_INSNS = 1_000_000`；在尝试执行超出预算的下一条指令前返回 `BpfRunError::InstructionBudgetExceeded`（`max_insns == 0` 时任何程序都不执行）。同时运行期对跳转目标、寄存器编号、未知指令/helper 与伪 CALL 编码 fail-closed，直接执行未验证程序也不会越过预算或越界跳转。
  - 方案：运行时 fuel 计数 + 显式预算测试入口；补单回边长循环截断、零预算与有限程序返回测试。
  - 状态：[X]
  - 详情：实现见 [src/kernel/privileged/debug/ebpf.rs](../../src/kernel/privileged/debug/ebpf.rs) 的 `BPF_MAX_EXEC_INSNS`/`BpfRunError`/`run_with_budget`/`jump_target`；内联单测 `interpreter_runs_and_enforces_instruction_budget`、`interpreter_rejects_invalid_helpers_and_clears_scratch`；决策记录 `DECISION-BPF-04`。

- **B-12 `LD_IMM64` 与 ctx LD 校验混用**
  - 描述：**已关闭（BPF-3）**。`verify_ld` 已按 `op` 分路径处理：`LD_IMM64`（`LD|IMM|DW`）采用 `u64::from(imm as u32) | (u64::from(u32_from_i16(off)) << 32)` 建模为 64 位常量，不再套用 ctx ±4096 偏移检查；`LD_ABS/LD_IND` 在 BPF-4 前显式拒绝，未知 LD 操作码拒绝；ctx 访问边界只由 `verify_ldx`/`verify_store` 按访问宽度校验，且 ctx 写入被拒绝（只读）。
  - 方案：已落地于 `verify_ld`/`verify_ldx`/`verify_store`；高位常量正测试、`u64::MAX+1` 常量建模负测试、`LD_ABS/LD_IND`/未知 LD 拒绝、ctx 宽度边界与 `BPF_PROG_LOAD` 端到端正负用例齐备。
  - 状态：[X]
  - 详情：实现见 [src/kernel/functions/debug/ebpf_verifier.rs](../../src/kernel/functions/debug/ebpf_verifier.rs) 的 `verify_ld`；解释器 `LD_IMM64` 组装语义见 `src/kernel/privileged/debug/ebpf.rs` 的 `exec_ld`；过渡决策见 `DECISION-BPF-03`。

### 解释器与 Helper

- **B-13 `LD_ABS/LD_IND` 包读取返回 0**
  - 描述：**已关闭（BPF-4）**。`LD_ABS`/`LD_IND` 仅允许 `SocketFilter`，支持 B/H/W/DW 宽度，按 `ctx.data` 做有界读取并按网络字节序（big-endian）转换；`LD_ABS` 要求 `dst=R0`/`src=0`/`off=0`，`LD_IND` 要求索引寄存器为已初始化标量且 `off=0`；越界返回 0；执行后 R1..R5 scratch 清零、R6..R9 保留，验证器同步将 R1..R5 标为未初始化。非 SocketFilter、错误 dst/src/off 或未知 LD 操作码均显式拒绝，不再静默返回 0。
  - 方案：验证器 `verify_ld` 按 prog type 与编码校验；解释器 `exec_packet_ld` 有界读取并做运行时纵深校验；补正/负测试覆盖各宽度、越界、间接索引、prog type 与 scratch 规则。
  - 状态：[X]
  - 详情：实现见 [src/kernel/functions/debug/ebpf_verifier.rs](../../src/kernel/functions/debug/ebpf_verifier.rs) 的 `verify_ld` 与 [src/kernel/privileged/debug/ebpf.rs](../../src/kernel/privileged/debug/ebpf.rs) 的 `exec_packet_ld`；验证器单测 6 例（BPF-4 新增）、解释器单测 `interpreter_packet_loads_are_bounded_and_big_endian`、宿主回归 `prog_load_packet_ld_contracts`；决策记录 `DECISION-BPF-04`。

- **B-14 `STX ATOMIC` 退化为普通 store**
  - 描述：**已关闭（BPF-3，验证器明确拒绝）**。`verify_store` 对 `(op & 0xe0) == opcode::ATOMIC` 的 STX 指令显式返回错误，禁止静默降级；解释器 `exec_st` 保留同判据纵深防线，直接执行未验证程序时也不把 ATOMIC 当普通 store 写入。`opcode::ATOMIC` 与 `exec_st` 无 XADD/CMPXCHG/FETCH_* 语义的边界已记录在 `DECISION-BPF-03`，后续若需并发原子语义另设计。
  - 方案：验证器拒绝 + 解释器纵深防线；负测试覆盖内联单测与 `BPF_PROG_LOAD` 端到端 `EINVAL`。
  - 状态：[X]
  - 详情：实现见 [src/kernel/functions/debug/ebpf_verifier.rs](../../src/kernel/functions/debug/ebpf_verifier.rs) 的 `verify_store` 与 `src/kernel/privileged/debug/ebpf.rs` 的 `exec_st`；决策记录 `DECISION-BPF-03`。

- **B-15 helper 集与语义不完整**
  - 描述：**基础语义已收口（BPF-4），helper 集仍待按 prog type 补全**。现有 6 个 helper 中 `KTIME_GET_NS` 已改用系统 uptime 纳秒；`TRACE_PRINTK` 明确为 ftrace marker（校验格式串指针/长度上限，记录 `(fmt_len, arg1)` 元数据并返回 0，不声称格式化或返回伪写入字节数）；未知 helper 返回 `-EINVAL`。helper 调用后 R1..R5 scratch 在验证器与解释器均失效/清零；`CALL` 仅接受 dst=0/src=0/off=0 的 helper 编码，BPF-to-BPF 伪调用显式拒绝。仍缺 `bpf_get_current_pid_tgid`、`bpf_get_current_comm`、`bpf_probe_read*`、`bpf_ringbuf_output`、`bpf_perf_event_output`、`bpf_tail_call` 等按类型 helper。
  - 方案：本轮先修正既有 helper 语义与 CALL 编码；后续 BPF-6 按 SocketFilter/Kprobe/Tracepoint 的最小可用集合逐项实现并补签名/边界测试；未支持 helper 继续 fail-closed。
  - 状态：[~]
  - 触发条件：按 BPF-6 挂载/执行闭环确定的 prog type 消费面继续补齐。
  - 详情：实现见 [src/kernel/privileged/debug/ebpf.rs](../../src/kernel/privileged/debug/ebpf.rs) 的 `BpfHelper::execute`/`exec_jmp`；验证器见 [src/kernel/functions/debug/ebpf_verifier.rs](../../src/kernel/functions/debug/ebpf_verifier.rs) 的 `verify_helper_call`；单测 `helper_ktime_and_trace_printk_marker_semantics`、`interpreter_rejects_invalid_helpers_and_clears_scratch`、`test_bpf4_helper_call_encoding_and_clobber`；决策记录 `DECISION-BPF-04`。

### 低优先级/可观测性

- **B-16 JIT 未实现**
  - 描述：**未实现（优化）**。模块文档明确“当前仅解释执行，JIT 编译后续实现”；`BpfInterpreter` 是唯一执行引擎。不是安全缺口，但性能与 Linux 差距大。
  - 方案：保持解释器为正确性基线；JIT 另立项，不阻塞 B-10/B-11 的验证器与预算；JIT 前先锁定位/边界契约，避免 JIT 绕过 verifier。
  - 状态：[~]
  - 触发条件：当出现真实 BPF 用户态需求或安全审计要求时，先按「BPF 关闭顺序」决策 B-01（Linux ABI 对齐或私有 ABI），再评估本项；0.1 不实装、不宣称。
  - 详情：模块头注释第 3 条；全仓无 JIT 符号。

- **B-17 `BPF_PROG_LOAD` attr/日志未接线**
  - 描述：**未接线（可观测性）**。`bpf_cmd_prog_load` 只读 `prog_type` / `insn_cnt` / `insns_ptr`；`name` 字段未读（`BpfProg.name` 保持全 0），license / log_level / log_buf 未处理；验证失败只返回 `EINVAL`，没有 verifier log 回用户。
  - 方案：按 Linux attr 布局解析 license/name/log_level/log_size/log_buf；验证失败把 `VerifyResult::Err` 文案写入 log_buf；补“失败日志可读”测试。若只支持私有 ABI，明确文档并拒绝非零 log 请求。
  - 状态：[~]
  - 触发条件：当出现真实 BPF 用户态需求或安全审计要求时，先按「BPF 关闭顺序」决策 B-01（Linux ABI 对齐或私有 ABI），再评估本项；0.1 不实装、不宣称。
  - 详情：`bpf_cmd_prog_load` 只读 `attr_u32(0)` / `attr_u32(4)` / `attr_u64(8)`；`BpfProg::new` 的 `name` 固定 `[0u8; 16]`；`prog_load` 的 `Err` 只走 klog。

### BPF 关闭顺序

- **先决策 B-01**：ABI 对齐还是私有 ABI，决定后面是否值得补命令面；未决策前不扩 B-02/B-17。
- **再补安全边界**：B-05 权限门、B-04 所有权/生命周期、B-10 路径敏感、B-11 指令预算。四项都比“多支持几个 helper”优先。
- **再补 map 语义**：B-06 Per-CPU、B-07 flags、B-08 `MapValuePtr`、B-09 配额。B-08 仍按旧册口径：当前保持 status-only，出现真实指针语义需求再按 A 方案立项。
- **最后补执行闭环**：B-02/B-03 挂载与 `PROG_TEST_RUN` → B-13 包读取 → B-14 原子 → B-15 helper 集 → B-16 JIT/B-17 日志。

### BPF 关联

- BPF 完整化计划：[bpf-completion-project.md](./bpf-completion-project.md)（BPF-0..BPF-8，B-01 已拍板方案 A，BPF-0/BPF-1/BPF-2 已收口，BPF_OBJ_PIN/GET 与跨进程 fd passing 排入 BPF-8）。
- K-3 条目：[decision-d-kview-retirement.md](./decision-d-kview-retirement.md) 的「K-3：BPF 验证器类型追踪」。
- K-4 路径：[k4-p8-implementation-path.md](./k4-p8-implementation-path.md)。
- 验证器：[src/kernel/functions/debug/ebpf_verifier.rs](../../src/kernel/functions/debug/ebpf_verifier.rs)。
- 运行时/Map/Helper：[src/kernel/privileged/debug/ebpf.rs](../../src/kernel/privileged/debug/ebpf.rs)。
- 形状锁：[host-tests/tests/bpf_verifier_types_shape_test.rs](../../host-tests/tests/bpf_verifier_types_shape_test.rs)。


## MM（内存管理）

### 索引

| 编号 | 条目 | 类型 | 影响 |
| --- | --- | --- | --- |
| MM-01 | 匿名 `MAP_SHARED` 已转实装（0.1 功能与帧计数均闭） | 0.1 发布阻塞（已闭） | QEMU 父子写读 e2e + 退出帧计数通过；独立 `munmap` 已随 `MM-02` 关闭 |
| MM-02 | fork 后独立 `munmap` / VMA 描述符独立化 | 后置（已由 TM-5 根治关闭） | fork 子进程复制独立 `MmStruct`/VMA，父子 `munmap`/`mprotect` 互不影响 |

### 匿名共享映射

- **MM-01 匿名 `MAP_SHARED` 已转实装（0.1 范围）**
  - 描述：**0.1 范围已闭**。用户已把既有“暂不实现”裁定覆盖为“0.1 转实装”，施工编排见 [v0.1-release-closure.md](./v0.1-release-closure.md) 的 R1-3 与 §4。当前 `mmap` 匿名分支对 `MAP_SHARED` 创建 `AnonShared` 对象并绑定到 VMA；缺页从对象取同一物理页；`fork` 页表克隆对共享区间只加 leaf 帧引用、跳过 COW；`munmap`/进程退出随 VMA 的 `Arc` 归零释放；`msync` 对匿名共享校验范围后 no-op。已通过：QEMU 30s 启动的父子写读 e2e（含 fork 前已触页与 fork 后子进程首次触页）、`MAP_PRIVATE` COW 隔离负测试、`msync` no-op 不破坏数据、两页共享映射解除；日志打印 `[ANONSHARED] PASS: ...+frames 471408/471420`，无 panic。退出帧计数以“共享映射仍在”为基线，munmap 后 `MemFree` 增加 12 KiB（两页共享数据 + 页表 leaf，≥ 两页门禁）；读数走 `sysinfo(2)` 的真实 PMM 字段，不再用硬编码内存数。M2 时期 VMA 列表曾跨 fork 共享，该限制已在 `MM-02`（TM-5）根治并关闭，见下文。
  - 方案：最小 shmem 对象 + 引用计数/生命周期 + `fork` 共享（跳过 COW）+ `munmap`/进程退出释放 + `msync` no-op。禁止静默降级为 `shared=false` 私有映射。**关闭验收** = 至少一个双进程（fork 后父子）写读可见的 e2e + 私有映射仍隔离的负测试 + `msync` 不破坏的负测试 + 文档契约同步；边界 = 无 swap、无文件后端、`mremap` 扩容显式 `ENOTSUP`、独立 `munmap` 归 `MM-02`。
  - 状态：[X]（0.1 功能、e2e 与退出帧计数均已闭；独立 `munmap` 由 `MM-02` 关闭）
  - 详情：对象见 [src/kernel/privileged/mm/anon_shared.rs](../../src/kernel/privileged/mm/anon_shared.rs)；入口见 [src/kernel/functions/mm/mmap.rs](../../src/kernel/functions/mm/mmap.rs) 匿名分支；缺页见 [src/kernel/privileged/mm/page_fault.rs](../../src/kernel/privileged/mm/page_fault.rs)；fork 共享见 [src/kernel/privileged/mm/cow.rs](../../src/kernel/privileged/mm/cow.rs) 与 [src/kernel/privileged/proc/proc_ops.rs](../../src/kernel/privileged/proc/proc_ops.rs)；契约锁见 [host-tests/tests/mmap_msync_contract_test.rs](../../host-tests/tests/mmap_msync_contract_test.rs)；施工设计与验收矩阵见 [v0.1-release-closure.md](./v0.1-release-closure.md) §4。

- **MM-02 fork 后独立 `munmap` / VMA 描述符独立化（已闭）**
  - 描述：**已由 TM-5 根治关闭**。fork 时 `Process::fork_mm_from` 经 `MmStruct::dup_for_fork` 复制独立 `MmStruct` 与 VMA 列表（`AnonShared` 仅 `Arc` 加引用、brk/mmap/mlock 元数据复制、新对象 `ref_count = 1` 并分配独立 per-mm `mm_cid`），页表仍走 COW 克隆；父/子随后 `munmap`/`mprotect` 只作用于各自 VMA 列表与页表。`CLONE_VM` 线程继续共享同一 `MmStruct`（`inherit_mm_from` + `mm_retain`）。
  - 方案：见 [tlb-mm-root-project.md](./tlb-mm-root-project.md) TM-5 详情与验收；双架构内核用例 `mm::vma_teardown::fork_mm_independent_descriptor`、宿主单测 `vma::tests::dup_for_fork_copies_metadata_and_vma_list_independently` 与契约测试更新。
  - 状态：[X]（TM-5 已落地并通过双架构构建、宿主/内核测试与门禁）
  - 详情：语义见 [docs/explain/explain-address-space.md](../explain/explain-address-space.md)；fork 复制入口见 [src/kernel/privileged/proc/process.rs](../../src/kernel/privileged/proc/process.rs) 的 `fork_mm_from` 与 `inherit_mm_from`；`dup_for_fork`/`mm_release` 见 [src/kernel/privileged/mm/vma.rs](../../src/kernel/privileged/mm/vma.rs)；写点登记见 `scripts/mm_swap_points.json`。
