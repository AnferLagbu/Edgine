# BPF 子系统完整化工程

> BPF 当前是封闭的解释器子集：最初只能创建 Hash/Array map、加载经简化验证的程序，缺少 Linux ABI 对齐、进程 FD 所有权、安全配额、完整验证器、运行时预算与程序挂载/执行闭环。本工程按「先定 ABI → 安全边界 → 验证器/运行时 → map 语义 → 执行闭环 → 可观测性与验收 → 对象持久引用与跨进程传递」推进，逐项关闭 [unimplemented-unwired-register.md](./unimplemented-unwired-register.md) 的 B-01..B-17（B-15 完整 helper 集与 B-16 JIT 保留为 `[~]` 后置边界）；BPF-6 收口时保留的显式拒绝边界已登记为 B-18..B-24（见「BPF-6 边界记账」）；用户批注要求把 `BPF_OBJ_GET`、`BPF_OBJ_PIN` 与跨进程 fd passing 纳入工程，**BPF-8** 已收口并把 bpffs 最小子集边界登记为 **B-25**；随后按用户裁定另立 [BPF 边界收口工程](./bpf-boundary-closure-project.md)，**BPF-9** 已收口 B-25a（bpffs 每挂载实例与命名空间隔离），**BPF-10** 已收口 B-25 剩余普通文件视图、pin 元数据操作与 `BPF_F_RDONLY/WRONLY` 访问模式并关闭 B-25；未实现的 `BPF_F_PATH_FD`/通用可写/链接/xattr 完整 Linux bpffs 扩展登记 B-26；**BPF-11** 已收口 B-18（inet `recvmsg`/`recvmmsg` 分散 iov 过滤）与 B-19（UDS `SO_ATTACH_BPF`/`SCM_RIGHTS` 过滤先后语义）。

## 工程计划 BPF: BPF 子系统完整化

### 背景

- **现状盘点（BPF-0 立项基线）**
  - 描述：立项时 `sys_bpf` 仅接受 Linux 编号的 0/1/2/3/5 五条命令；`BpfSubsystem` 用全局 `BTreeMap<u32, Arc<...>>` 保存对象并返回全局编号，不是进程 fd；`BpfMapType`/`BpfProgType` 枚举值、attr 布局和 helper 编号与 Linux UAPI 不一致；验证器仍是线性遍历，条件跳转不分叉，解释器无指令预算；`BpfSubsystem::prog_run` 无任何生产调用者，`BPF_PROG_LOAD` 后程序无法执行。BPF-1 已改写命令/对象/fd 基线，BPF-2 已补权限门与配额，当前状态以上文目标与台账为准。
  - 方案：把 [unimplemented-unwired-register.md](./unimplemented-unwired-register.md) 的 B-01..B-17 作为唯一缺口台账，BPF-6 边界 B-18..B-24 同册记账；本册作为施工编排与验收依据；每批关闭相应条目时同步更新台账证据，不另造第二份缺口清单。
  - 状态：[X]（基线已盘点，证据见台账 BPF 节）
- **0.1 冻结与解冻**
  - 描述：B-01..B-17 曾在 0.1 阶段统一冻结为 `[~]`，不启用、不宣称 BPF。当前已按用户批注解冻并重启「BPF 子系统完整化」立项；解冻不等于允许继续扩展现有私有表面，第一件事仍是决策 B-01。
  - 方案：本册立项后，在 B-01 拍板前不扩命令面、不改枚举值、不接挂载点；仅允许先做验证器/运行时内部的 correctness 收口（若提前开工须与 B-01 方案兼容）。
  - 状态：[X]
- **架构归属边界**
  - 描述：BPF 机制（map/prog 存储、对象表、解释器、helper 执行、hook 触发）落在 `privileged/debug/`，策略（验证器、权限判定、ABI 解析后的策略选择）落在 `functions/debug/`；map 参数与内存配额作为 privileged 对象创建不可绕过的底层不变量集中校验（`BPF_MAX_*`），functions 入口负责 ABI 字段解析并原样传播错误码；`functions` 层保持 100% safe Rust，不引入 `unsafe` 或 `#[allow]`/`#[expect]` 抑制。
  - 方案：跨层只经 safe 包装与既有 trait（如 `BpfVerifier`）交互；新增 unsafe 必须按 F4 写 SAFETY 注释并进安全审计；不把用户指针生命周期、map value 指针等机制硬塞进 functions。
  - 状态：[X]

### 目标

- **BPF-0 立项、边界与 B-01 ABI 决策**
  - 描述：建立本计划册并冻结阶段顺序；完成 B-01 二选一（Linux UAPI 对齐或 Edgine 私有 ABI），拍板后再启动实现批次。
  - 方案：决策项与取舍见下文「B-01 方案对比」；用户已拍板方案 A（Linux `bpf(2)` UAPI），决策记录见 `DECISION-BPF-01` 并已同步 [unimplemented-unwired-register.md](./unimplemented-unwired-register.md)。
  - 状态：[X]
- **BPF-1 ABI/UAPI 基础与对象模型**
  - 描述：按 B-01 结论冻结 syscall/命令/枚举/attr/helper 编号与错误码；把 map/prog 从全局编号改为按方案定义的进程 FD 或明确私有 handle 语义，补齐 `close`/引用计数/回收与跨进程隔离。
  - 方案：覆盖 B-01、B-04；已按方案 A 落地 `edgine-abi::bpf` 单源常量/attr 偏移/`BpfMapInfo`/`BpfProgInfo` 布局，拆除 privileged 全局 map/prog 表与全局 fd，functions 层解析 `union bpf_attr` 并将 `BpfMapFile`/`BpfProgFile` 安装进当前进程 fd 表（`close`/`dup`/跨进程隔离），实现 `BPF_MAP_CREATE/LOOKUP/UPDATE/DELETE`、`BPF_PROG_LOAD`、`BPF_OBJ_GET_INFO_BY_FD`；未支持命令/类型/非零尾字段 fail-closed。
  - 状态：[X]
- **BPF-2 权限门与资源配额**
  - 描述：`sys_bpf` 不再无门槛可用；未授权进程返回 `EPERM`，跨进程对象不可越权访问；map 参数与内存上限统一校验，避免用户参数导致内核 panic/OOM。
  - 方案：覆盖 B-05、B-09；已落地 `SYSTEM_CAP_BPF`（SYSTEM 域 bit11）专用能力位并接入 `bpf_syscall` 入口权限门（无能力统一 `EPERM`，权限门先于命令解析；bootstrap PWM 0 恒有）；集中定义 `BPF_MAX_KEY_SIZE=512`、`BPF_MAX_VALUE_SIZE=4096`、`BPF_MAX_ENTRIES=65536`、`BPF_MAX_MAP_BYTES=4 MiB` 与保守元数据开销估算；零值/越界/Array 非 1/2/4/8 key_size 返回 `EINVAL`，组合超内存预算与可失败分配（`try_reserve_exact`）返回 `ENOMEM`，不 panic。
  - 状态：[X]
  - 详情：实现见 `src/kernel/privileged/sgeg/capability.rs`（`SYSTEM_CAP_BPF`）、`src/kernel/privileged/debug/ebpf.rs`（`validate_map_params`/`estimate_map_bytes`/`BpfMap::create_with_name` 与 `update` 可失败分配）、`src/kernel/functions/debug/ebpf.rs`（`current_has_bpf_capability` 权限门、`bpf_copy_in`/value 缓冲 `ENOMEM` 路径）；回归锁见 `host-tests/tests/bpf_uapi_abi_test.rs` 的 `bpf_syscall_requires_system_bpf_capability` 与 `map_create_enforces_parameter_and_memory_quotas`。
- **BPF-3 验证器完整化**
  - 描述：验证器从单路径线性遍历升级为控制流图（CFG）工作队列与状态合并，拒绝未初始化寄存器在合流点使用；修复 `LD_IMM64` 与 ctx 偏移校验混用；不再静默接受 `STX ATOMIC` 退化。
  - 方案：覆盖 B-10、B-12、B-14；对每条可达边传播 `RegState`，合流取保守交集；`LD_IMM64` 作为常量加载不做 ctx 偏移校验；`LD_ABS/LD_IND` 与 ctx 访问分路径校验；`STX ATOMIC` 要么实现原子语义，要么验证器明确拒绝，禁止静默降级。
  - 状态：[X]
  - 详情：实现见 `src/kernel/functions/debug/ebpf_verifier.rs` 与 `src/kernel/privileged/debug/ebpf.rs`。① CFG：直线程序保留零状态表快路径，含跳转/提前 EXIT 程序走工作队列；`states` 仅按指令数分配并 `try_reserve_exact`，合流 `merge_reg` 取保守交集（`NotInit` 优先、不同指针类型/栈偏移归零、标量仅同值常量保留），工作项预算 `BPF_MAX_VERIFY_WORK_ITEMS = BPF_MAX_INSNS * 16`；EXIT 强制 R0 为已初始化标量，新增 `insn_cnt == insns.len()` 一致性检查。② B-12：`LD_IMM64` 按 `imm | (u32_from_i16(off) << 32)` 建模为 64 位常量且不做 ctx 检查；`LD_ABS/LD_IND` 在 BPF-4 前显式拒绝，未知 LD 操作码拒绝；ctx 读取按访问宽度复核窗口，ctx 写入拒绝（`BpfCtx::data` 只读）。③ B-14：验证器拒绝所有 `STX | ATOMIC`，解释器 `exec_st` 增加同判据纵深防线，不做普通 store。④ 测试：`ebpf_verifier.rs` 内联单测 50 例（新增 branch-uninit、双路常量/指针 provenance、同栈偏移合流、工作预算超限、EXIT R0、LD_IMM64 高位/常量溢出、LD_ABS/IND/未知 LD、ctx 只读、ATOMIC 拒绝等 11 例）；`host-tests/tests/bpf_uapi_abi_test.rs` 增至 9 例，新增 `BPF_PROG_LOAD` 端到端高位 LD_IMM64 成功、branch-uninit/LD_ABS/ATOMIC 拒绝。决策记录见 `DECISION-BPF-03`。
- **BPF-4 运行时预算与解释器语义**
  - 描述：解释器增加指令预算与超限错误，防止单回边无限循环占满 CPU；补齐最小 packet 读取语义；helper 返回语义与时间单位按真实内核语义修正。
  - 方案：覆盖 B-11、B-13、B-15（基础部分）；运行时每条程序执行路径累计指令数超过 `BPF_MAX_EXEC_INSNS` 即终止并返回错误；`LD_ABS/IND` 按 `ctx.data` 有界读取，越界返回 0 或错误；`KTIME_GET_NS` 做频率换算，`TRACE_PRINTK` 明确是 ftrace 标记还是格式化实现；helper 签名与调用规则进验证器。
  - 状态：[X]
  - 详情：实现见 `src/kernel/privileged/debug/ebpf.rs` 与 `src/kernel/functions/debug/ebpf_verifier.rs`。① B-11：新增 `BPF_MAX_EXEC_INSNS = 1_000_000` 与 `BpfRunError`，`BpfInterpreter::run` 委托 `run_with_budget`；每条实际执行指令计 1 步，超限返回 `InstructionBudgetExceeded`（零预算不执行），运行期跳转/寄存器/未知指令/helper 均 fail-closed。② B-13：`LD_ABS/LD_IND` 仅允许 SocketFilter，支持 B/H/W/DW、`dst=R0`、`off=0`；`LD_ABS` 要求 `src=0`，`LD_IND` 要求索引为已初始化标量；按 `ctx.data` 有界读取并转网络字节序，越界返回 0；R1..R5 为 scratch（验证器标未初始化、解释器清零），R6..R9 保留。③ B-15 基础：`KTIME_GET_NS` 改用系统 uptime 纳秒；`TRACE_PRINTK` 明确为 ftrace marker，校验指针与 256 字节长度上限，记录 `(fmt_len, arg1)` 并返回 0（不返回伪字节数），越界/超长返回 `-EINVAL`；未知 helper 返回 `-EINVAL`；`CALL` 仅接受 dst=0/src=0/off=0 的 helper 编码并拒绝 BPF-to-BPF 伪调用，调用后 R1..R5 在验证器与解释器同步失效/清零。④ 测试：`ebpf_verifier.rs` 单测 56 例（新增 6 例 BPF-4 packet/helper CALL 规则）；priv 解释器单测 9 例（新增预算、packet 有界读取、helper 语义与 scratch 清零 4 例）；`bpf_uapi_abi_test.rs` 增至 10 例（新增 `prog_load_packet_ld_contracts`）；`bpf_verifier_types_shape_test.rs` 增至 5 例。决策记录见 `DECISION-BPF-04`。
- **BPF-5 Map 语义完整化**
  - 描述：Per-CPU map 不再静默退化为共享 map；update flags 实现 `BPF_ANY`/`BPF_NOEXIST`/`BPF_EXIST`；`MAP_LOOKUP_ELEM` 指针语义按 ABI 决策落位，不能把状态码冒充指针。
  - 方案：覆盖 B-06、B-07、B-08，配额上限复用 BPF-2 的 B-09；按 Linux ABI 实现 Per-CPU 存储槽（每 CPU 独立 value、user 缓冲按 `round_up(value_size, 8)` 步长串行化）、`BPF_ANY`/`BPF_NOEXIST`/`BPF_EXIST` 条件更新（冲突 `EEXIST`/`ENOENT`、未知 flags `EINVAL`）与 `MapValuePtr`/`MapValuePtrOrNull` 验证器 provenance + 运行时快照 arena（空检查、边界、代际失效与写穿；不暴露裸指针）。
  - 状态：[X]
  - 详情：实现见 `src/kernel/privileged/debug/ebpf.rs`、`src/kernel/functions/debug/ebpf.rs`、`src/kernel/functions/debug/ebpf_verifier.rs`。① B-06：`BpfMapData` 增 `PerCpuHash(BTreeMap<Vec<u8>, Vec<Vec<u8>>>)` 与 `PerCpuArray(Vec<Option<Vec<Vec<u8>>>>)`，`lookup_current_cpu`/`update_current_cpu` 按 CPU 选择独立槽，`lookup_all_cpus`/`update_all_cpus` 按 `percpu_value_stride(value_size) = round_up(value_size, 8)` 与 `map_cpu_count() = smp::get_cpu_count().max(1)` 处理用户态全 CPU 缓冲（空洞补 0）；`PerCpuHash`/`PerCpuArray` 创建成功且配额估算复用 BPF-2，`ProgArray`/`PerfEventArray` 继续 `EOPNOTSUPP` 不静默降级；新增 `BpfMap` 具名锁类 `BPF_MAP.bpf_map_inner`（7 处取锁点归类）（层级 14 独立叶锁，同步 `scripts/lock_class_order.json` 与 `docs/explain/ref-lock-order.md`）。② B-07：`validate_update_flags` 仅接受 `BPF_ANY/BPF_NOEXIST/BPF_EXIST`（非法 `-EINVAL`），`check_update_flags` 对已存在 + NOEXIST 返回 `-EEXIST`、不存在 + EXIST 返回 `-ENOENT`；Hash/Array/Per-CPU 路径一致校验，functions 层原样透传 flags，不再预拒绝。③ B-08：验证器新增 `RegType::MapValuePtr`/`MapValuePtrOrNull` 与 `RegState.map_id`，`prog_load_with_maps` 传入 `BpfMapMeta` 元数据；map helper 要求 R1 为常量 map fd 并校验已加载 map，`lookup` 返回可空指针、`update/delete/lookup` 使同 map 旧指针失效；未做 64 位 `JEQ/JNE imm=0` 空检查的 `MapValuePtrOrNull` 禁止解引用；LDX/STX 与 helper 指针参数按 `value_size` 做边界检查，MapValuePtr 不与 Scalar/StackPtr/CtxPtr 互冒充；解释器 `BpfMapValueArena` 最多保存 `BPF_MAX_MAP_VALUE_SNAPSHOTS = 16` 个快照（同 map 新 lookup 使旧快照失效），`LDX`/`STX` 只按 arena 快照读写、STX 写穿经 `commit_value_at_generation` 校验代际，过期返回 `InvalidMapValue`/`-EAGAIN`，从不裸解引用寄存器地址；`STX ATOMIC` 继续显式拒绝。④ 测试：`ebpf_verifier.rs` 内联单测 57 例（新增 `test_bpf5_map_value_ptr_null_check_bounds_and_lifetimes` 覆盖空检查、越界、旧指针失效、helper 指针与缺元数据拒绝）；priv 单测 14 例（Per-CPU 双槽隔离/stride 填充、flags 冲突、arena 写穿/失效、helper 与解释器 lookup→空检查→LDX/STX 往返）；`bpf_uapi_abi_test.rs` 12 例（新增 `map_percpu_and_update_flags_contracts`、`prog_load_map_value_ptr_contracts`）；`bpf_verifier_types_shape_test.rs` 6 例（新增 `bpf5_percpu_update_flags_and_map_value_ptr_contracts`）。决策记录见 `DECISION-BPF-05`。
- **BPF-6 程序挂载/执行闭环**
  - 描述：`BPF_PROG_LOAD` 之后程序能被真实触发或经 `BPF_PROG_TEST_RUN` 运行并回写 retval；`SocketFilter` 有最小可用挂载点，`Kprobe`/`Tracepoint` 在未实现挂载前由验证器/加载入口诚实拒绝。
  - 方案：覆盖 B-02、B-03、B-15（按 prog type 补齐）；已落 `BPF_PROG_TEST_RUN` 闭环与 SocketFilter 的 `setsockopt(SO_ATTACH_BPF/SO_DETACH_BPF)` 挂载/卸载 ABI，在 inet `recvfrom` 与 `SocketFile::read_at` 接收路径执行过滤器，`recvmsg` 对已挂过滤器 fail-closed；验证器/加载入口只允许 SocketFilter，按 `__sk_buff.len` 最小布局校验 ctx，helper 白名单按 prog type 解析并补 `bpf_get_current_pid_tgid`；加载期钉住当前进程 map 引用，避免 fd 关闭/复用造成错误访问。
  - 状态：[X]
  - 详情：实现见 `src/rust/edgine-abi/src/bpf.rs`、`src/rust/edgine-abi/src/socket.rs`、`src/kernel/privileged/debug/ebpf.rs`、`src/kernel/functions/debug/ebpf.rs`、`src/kernel/functions/debug/ebpf_verifier.rs`、`src/kernel/functions/net/socket_file.rs`、`src/kernel/functions/net/syscall.rs`、`src/kernel/privileged/net/syscall.rs`。① `BPF_PROG_TEST_RUN`：最小 attr 64 字节，支持 `prog_fd`/`data_in`/`data_out`/`ctx_in`/`ctx_out`/`retval`/`duration` 回写；`repeat` 仅接受 0/1（>1 `EOPNOTSUPP`），输入报文上限 65535；可选 ctx 必须恰为 68 字节并强制回写 `__sk_buff.len`；`data_out`/`ctx_out` 容量不足返回 `ENOSPC`，关闭 prog fd 后 `EBADF`；执行失败 fail-closed `EINVAL`。② SocketFilter 挂载：按 Linux ABI 走 `setsockopt(SOL_SOCKET, SO_ATTACH_BPF, &prog_fd, 4)` / `SO_DETACH_BPF`（`SO_DETACH_BPF=27`、`SO_ATTACH_BPF=50`），要求 `SYSTEM_CAP_BPF`、fd 必须为已加载 SocketFilter、UDS 显式 `EOPNOTSUPP`；`BPF_PROG_ATTACH/DETACH` 因 cgroup/LSM 等真实挂载目标未实现继续 `EOPNOTSUPP`。③ 触发路径：`SocketFile::read_at` 与 inet `recvfrom` 对报文执行过滤器，返回 0 丢弃（recvfrom 继续收下一包，非阻塞无后续数据由底层 `EAGAIN`），返回正数按原报文长度截断，运行错误 fail-closed `EINVAL`；已挂过滤器的 inet `recvmsg` 显式 `EOPNOTSUPP` 防旁路（`recvmmsg` 同路径）。④ 类型与 helper：仅 `BPF_PROG_TYPE_SOCKET_FILTER` 可加载，Kprobe/Tracepoint 在入口 `EOPNOTSUPP`；验证器 ctx 仅允许偏移 0 宽度 4 的 `len` 读取；helper 白名单按 prog type 解析，SocketFilter 允许 map lookup/update/delete、ktime、smp processor、trace_printk 与新增 `bpf_get_current_pid_tgid`（返回 `(tgid<<32)|pid`）。⑤ 加载期 map 钉住：`prog_load_with_map_table` 从当前进程 fd 表派生只读元数据并把 `Arc<BpfMap>` 表钉进 `BpfProg`，`prog_run` 只使用钉住表，原 map fd 关闭后程序仍可运行且不受 fd 复用影响。⑥ 锁序：新增 `SOCKET_FILE.socket_bpf_filter` 锁类（层级 14，`scripts/lock_class_order.json` 与 `docs/explain/ref-lock-order.md` 同批登记），锁内只克隆/替换 `Arc<BpfProg>`，执行在锁外。⑦ 边界：Kprobe/Tracepoint 挂载点、`BPF_PROG_ATTACH` 目标、`recvmsg` 分散 iov 过滤与 `repeat>1`/per-CPU 测试运行留待后续；B-15 完整 helper 集（comm/probe_read/ringbuf/tail_call 等）随对应 prog type 挂载点再扩。决策记录见 `DECISION-BPF-06`。
- **BPF-7 可观测性、文档与全链验收**
  - 描述：`BPF_PROG_LOAD` 读取 name/license/log_level/log_buf 并按约定回写 verifier log；用户态最小探针与双架构 QEMU 腿验证创建→加载→执行→关闭回收全链；同步 `docs/explain/`（若新增现状面）、宿主契约锁与台账。
  - 方案：覆盖 B-17；新增私有/公有 ABI 常量单源（`edgine-abi` 若选 Linux ABI 可直接引用 Linux 编号表），补 host 形状锁、内联测试与 QEMU 探针标记，跑 §2.3 七门槛后收口。
  - 状态：[X]
  - 详情：实现见 `src/rust/edgine-abi/src/bpf.rs`（`BPF_LOG_LEVEL1/LEVEL2/STATS/FIXED/BPF_LOG_LEVEL_MASK` 单源常量）、`src/kernel/privileged/debug/ebpf.rs`（`BpfLoadError { errno, verifier_log }`，`prog_load_with_map_table`/`verify_loaded_prog` 保留拒绝文案与错误码）、`src/kernel/functions/debug/ebpf.rs`（`parse_prog_load_log`/`write_prog_load_log`/`prog_load_success_log`，`bpf_cmd_prog_load` 先校验日志请求，失败/成功分别回写 verifier 文案/`verified: insns=N\n` 摘要，写入走 `bpf_copy_out` 用户指针校验路径且写失败不安装 fd）。① 契约：`log_level==0` 时 `log_size`/`log_buf` 必须为 0；仅支持 `BPF_LOG_LEVEL1`，`BPF_LOG_LEVEL2/STATS/FIXED` 及其组合 `EOPNOTSUPP`，未知位/矛盾组合/level1 缺 `log_buf` 或 `log_size` `EINVAL`；日志按 `log_size-1` 截断并追加 NUL，截断不改变原验证结果 errno（验证失败保持 `EINVAL`/`EPERM` 等），非法用户指针 `EFAULT`。② 用户态：`src/user/lib/src/sys/bpf.rs` 薄封装 + `SYS_BPF` 重导出；`src/user/init-test/src/bpf_probe.rs` 覆盖 Hash map 创建/更新/查询、失败日志含 `EXIT`、带日志成功加载、`OBJ_GET_INFO_BY_FD` 元数据、`PROG_TEST_RUN` 返回 `retval=1`、关闭 prog fd 后 `OBJ_GET_INFO_BY_FD` 返回 `-EBADF`、map fd 回收，输出 `[BPF] PASS: create_load_execute_close_chain`。③ QEMU/门禁：`scripts/make_initramfs_cpio.py` 增加 `bpf-probe` 标记，新增 `scripts/qemu_bpf_probe_test.sh` 双架构脚本并接入 `ci/audit.sh` full 档（`audit_qemu_bpf_probe.log`）。④ 宿主锁：`host-tests/tests/bpf_uapi_abi_test.rs` 新增失败/成功/截断/非法指针与日志请求负契约用例（19 例），`bpf_verifier_types_shape_test.rs` 新增 `bpf7_verifier_log_contracts`（8 例）。决策记录见 `DECISION-BPF-07`。
- **BPF-8 对象持久引用与跨进程传递（`BPF_OBJ_PIN`/`BPF_OBJ_GET`/`SCM_RIGHTS`）**
  - 描述：承接用户批注「安排进工程」；补齐 `BPF_OBJ_PIN`/`BPF_OBJ_GET` 持久引用与 bpffs 最小子集，并补 BPF map/prog fd 经 UDS `SCM_RIGHTS` 跨进程传递的共享、权限与回收专项验收。
  - 方案：按 Linux `union bpf_attr` 在 `edgine-abi::bpf` 补 `BPF_OBJ_PIN`/`BPF_OBJ_GET` 常量、attr 最小长度/字段偏移与对象文件 flags；新增 `FsType::BpfFs` 与 `functions::fs::bpffs` 最小伪文件系统（目录 + 叶节点 pin、pin/get/unpin/rmdir、路径校验、refcount 回收、权限门、配额）；`bpf_syscall` 接入 `BPF_OBJ_PIN`/`BPF_OBJ_GET` 并保持 fail-closed；宿主回归锁、双架构 QEMU 探针验证 pin/get、重复 pin、unpin 后 `ENOENT`、SCM_RIGHTS 跨进程共享与接收方权限门，同步台账与边界记账。
  - 状态：[X]
  - 详情：① ABI：`src/rust/edgine-abi/src/bpf.rs` 新增 `BPF_OBJ_PIN=6`/`BPF_OBJ_GET=7`、PIN attr 最小 16 字节（`pathname=0`、`bpf_fd=8`、`file_flags=12`）、GET attr 最小 16 字节（12..16 对齐填充须 0）、`BPF_F_RDONLY=1<<3`/`BPF_F_WRONLY=1<<4`。② bpffs：`fs/vfs_types.rs` 增加 `FsType::BpfFs`（`from_name("bpffs")`、`as_str`、`is_nodev`），`fs/mod.rs` 注册 `"bpffs"`，`fs/vfs_mount.rs` 通用挂载分支纳入 `BpfFs`；`functions/fs/bpffs.rs` 以静态目录表与 pin 表（各上限 256）保存 `Arc<BpfMap>`/`Arc<BpfProg>` 强引用，支持 `stat`/`mkdir`/`unlink`/`rmdir`/`resolve_path`，`open`/`read`/`write`/`readdir`/`rename`/`chmod`/`chown`/`seek` 显式 `EOPNOTSUPP`；目录/取消 pin/删目录权限经 `functions/fs/authorize.rs::require_system_bpf`（SYSTEM 域 `SYSTEM_CAP_BPF`）出口检查，不绕过 fs/SGEG 边界；`fs_init` 仅在当前挂载表无 bpffs 挂载时清残留 pin 状态。③ 命令：`functions/debug/ebpf.rs` 实现 `bpf_cmd_obj_pin`/`bpf_cmd_obj_get`，路径须解析到当前挂载表中的 bpffs 挂载；空路径/非法 UTF-8/attr 尾非零/未知 flags/双向 flags 返回 `EINVAL`，已知 `BPF_F_RDONLY|BPF_F_WRONLY` 返回 `EOPNOTSUPP`，NULL pathname `EFAULT`；PIN 的 fd 必须为当前进程 BPF map/prog（否则 `EBADF`），重复 pin `EEXIST`、父目录缺失 `ENOENT`、父节点为叶节点 `ENOTDIR`、根/目录 `EISDIR`、配额满 `ENOSPC`；GET 从 pin 重建 fd（`install_bpf_file`），unpin 后 `ENOENT`，根/目录 `EISDIR`；对象 fd 经 `close` 后 pin 仍持有引用，取消 pin 且无 fd 后由 `Arc` 回收。④ 跨进程：`BPF_OBJ_GET` 重建的 map/prog fd 与 `SCM_RIGHTS` 传递的 `OpenFile` 句柄共享同一 `Arc` 对象；探针中父进程发送 map fd 后关闭原 fd，子进程接收并更新 key=7 为 `0x0bad_f00d_cafe_1234`，父进程经 bpffs GET 观察到共享新值并验证 prog GET 后 `PROG_TEST_RUN` retval=1；子进程调用 `auth_create`/`auth_login` 切换为无 `SYSTEM_CAP_BPF` 的普通身份后，对已收到的 BPF fd 发起 BPF 调用返回 `EPERM`，验证权限门不随 fd 传递失效。负控制：发送 `-1` 返回 `EBADF` 且不污染消息队列；8 字节控制缓冲接收有效 BPF fd 时 `MSG_CTRUNC` 且不交付 fd、原 fd 仍有效。⑤ 顺带修复探针暴露的基础缺陷：`privileged/sgeg/csprng.rs` 盐熵回退路径 `idx * 常量` 改为 `wrapping_mul`（无 RDRAND 的 QEMU 下生成多字节盐会乘法溢出 panic）；`privileged/sgeg/identity.rs::generate_pwm` 清最高位，保证系统调用 ABI 的 PWM 正值约定（否则约一半身份 `auth_create`/`auth_login` 返回负数被误判失败），回归锁 `sgeg_login_arg_order_test::generated_pwm_is_positive_and_salt_fallback_is_overflow_free`。⑥ 用户态与门禁：`src/user/lib/src/sys/process.rs` 增 `auth_create` 薄封装，`bpf_probe.rs` 追加 `[BPF] PASS: obj_pin_get_scm_rights`（失败 `[BPF] FAIL: <step>`）；`scripts/qemu_bpf_probe_test.sh` 同时等待 BPF-7 与 BPF-8 两个 PASS 标记，双架构通过；宿主回归锁 `host-tests/tests/bpf_obj_pin_get_test.rs` 7 例覆盖 ABI/挂载/注册表、pin→close→get、重复 pin/配额/错误码、unpin/rmdir、权限门与源码契约。边界见 `DECISION-BPF-08` 与台账 B-25。

- **BPF-9 边界收口（批次 1）：bpffs 每挂载实例与挂载命名空间隔离（B-25a）**
  - 描述：承接 BPF-8 残留边界，按用户裁定单独立项「BPF 边界收口-1」，把 bpffs 目录/pin 表从全局静态锁迁为每挂载 `BpfFs` 实例，补齐多挂载/克隆命名空间/卸载重挂的隔离与回收语义；完整施工编排见 [bpf-boundary-closure-project.md](./bpf-boundary-closure-project.md)。
  - 方案：VFS 增 `MountFsRef::{Static, Owned}` 与 `BpfPinObject` / `FileSystem::{fs_bpf_pin, fs_bpf_get}` 扩展钩子；`VfsMount` 由 `Copy` 改为 `Clone` 并持有每挂载 `Arc<dyn FileSystem>`；`FsType::BpfFs` 挂载分支每调用创建 `Arc<BpfFs>`；`VFS_MANAGER::mount_with_fs_instance_idx` 注册绑定，卸载清空绑定释放 `Arc`，克隆挂载命名空间复制同一 `Arc`；`BpfFs` 实例内 `BPFFS_STATE.bpffs_state` 具名叶锁（层级 11）；`BPF_OBJ_PIN/GET` 经路径解析到的挂载实例分派；新增宿主隔离测试与 QEMU 双挂载探针断言。
  - 状态：[X]
  - 详情：实现见 [src/kernel/functions/fs/vfs_types.rs](../../src/kernel/functions/fs/vfs_types.rs)（`BpfPinObject`/`MountFsRef`/trait 扩展）、[vfs_manager.rs](../../src/kernel/functions/fs/vfs_manager.rs)（`VfsMount` 实例绑定、`mount_with_fs_instance_idx`、卸载清绑定、挂载表克隆）、[vfs_mount.rs](../../src/kernel/functions/fs/vfs_mount.rs)（`FsType::BpfFs` 每挂载实例化）、[bpffs.rs](../../src/kernel/functions/fs/bpffs.rs)（实例内目录/pin 表与锁、`fs_bpf_pin/get`）、[ebpf.rs](../../src/kernel/functions/debug/ebpf.rs)（`resolve_bpffs_mount` 返回挂载绑定并调用实例 trait 方法）。回归锁：[bpf_obj_pin_get_test.rs](../../host-tests/tests/bpf_obj_pin_get_test.rs)（7 例更新为挂载实例操作）、新增 [bpf_bpffs_isolation_test.rs](../../host-tests/tests/bpf_bpffs_isolation_test.rs)（2 例：独立双挂载隔离、克隆命名空间共享/卸载重挂隔离）；QEMU 探针 `src/user/init-test/src/bpf_probe.rs` 追加第二 bpffs 挂载 `/sys/fs/bpf2` 跨实例隔离与同对象双 pin 生命周期断言（仍输出 `[BPF] PASS: obj_pin_get_scm_rights`）。锁序：`BPFFS_STATE.bpffs_state` 由 symbol 锚迁为 lockdep 锚并保持层级 11，`scripts/lock_class_order.json` 与 `docs/explain/ref-lock-order.md` 同批更新。决策记录见 `DECISION-BPF-09`；B-25 由 `[]` 转为 `[~]`（隔离部分关闭，剩余对象文件 flags/普通文件视图继续挂账）。

- **BPF-10 边界收口（批次 2）：bpffs 普通文件视图、pin 元数据操作与对象文件访问模式（B-25 剩余）**
  - 描述：承接 BPF-9 的 B-25 剩余边界，按用户「继续推进边界收口」裁定落地 bpffs 普通文件视图、pin 文件元数据操作与 `BPF_OBJ_GET` 的 `BPF_F_RDONLY`/`BPF_F_WRONLY` 访问模式约束；施工编排见 [bpf-boundary-closure-project.md](./bpf-boundary-closure-project.md)。
  - 方案：`BpfAccessMode` + `fs_bpf_authorize` + `fs_bpf_pin` 记录属主；`BpfMapFile` 持有访问模式并门控 map 元素操作；`BpfMap::debug_dump` 提供有界调试文本；`bpffs.rs` 重写为共享 `Arc` 状态 inode 视图（目录/文件 open/read/readdir/seek、reject 写入/截断、pinned prog open `EIO`、元数据/rename/chmod/chown）；更新宿主回归并给 QEMU 双架构探针追加视图/访问模式断言。
  - 状态：[X]
  - 详情：实现见 [src/kernel/functions/fs/vfs_types.rs](../../src/kernel/functions/fs/vfs_types.rs)（`BpfAccessMode::{ReadOnly, WriteOnly, ReadWrite}`、`fs_bpf_authorize`、`fs_bpf_pin(..., SubjectId)`）、[src/kernel/functions/fs/bpffs.rs](../../src/kernel/functions/fs/bpffs.rs)（默认 `0755`/`0600` 元数据、根属主 0、pin 属主、目录 `open(RDONLY)`/`readdir`、map 文件只读 `debug_dump` 视图、pinned prog `EIO`、写入/截断无权限 `BadFd`/有权限 `NotSupported`、`open(TRUNC|APPEND)` `NotSupported`、`seek(Set|Cur)`/`End` `NotSupported`、`rename`/`chmod`/`chown`、SGEG `FS_CAP_READ/WRITE` 与 `SYSTEM_CAP_BPF` 权限门）、[src/kernel/functions/debug/ebpf.rs](../../src/kernel/functions/debug/ebpf.rs)（`BpfMapFile` 访问模式、`BPF_MAP_LOOKUP_ELEM` 无读权限 `EPERM`、`UPDATE/DELETE` 无写权限 `EPERM`、`parse_obj_get_access` 仅接受 `0`/`BPF_F_RDONLY`/`BPF_F_WRONLY`、`validate_obj_pin_flags` 仅接受 0）、[src/kernel/privileged/debug/ebpf.rs](../../src/kernel/privileged/debug/ebpf.rs)（`BpfMap::debug_dump` 固定警告头、map 头与 Hash/Array/PerCpuHash/PerCpuArray 条目，`BPF_MAP_DUMP_MAX_BYTES = 64 KiB`，超限 `# truncated`）。回归锁：[bpf_obj_pin_get_test.rs](../../host-tests/tests/bpf_obj_pin_get_test.rs)（9 例，新增 `bpffs_file_view_readdir_and_metadata_contracts`、`obj_get_access_modes_enforce_map_ops`；更新 fail-closed flags 期望）、[bpf_bpffs_isolation_test.rs](../../host-tests/tests/bpf_bpffs_isolation_test.rs)（2 例保持）；QEMU 探针 [bpf_probe.rs](../../src/user/init-test/src/bpf_probe.rs) 追加目录 readdir、map 文件只读调试文本/写 fail-closed、只写 open、GET 访问模式与 PIN 非零 flags 断言，双架构仍输出 `[BPF] PASS: create_load_execute_close_chain` 与 `[BPF] PASS: obj_pin_get_scm_rights`。决策记录见 `DECISION-BPF-10`；B-25 由 `[~]` 转为 `[X]`；`BPF_F_PATH_FD`、通用可写/链接/xattr 等完整 Linux bpffs 扩展仍显式 fail-closed，登记为 B-26。

- **BPF-11 边界收口（批次 3）：socket 接收路径过滤完整化（B-18 + B-19）**
  - 描述：承接 BPF-6 记账的 B-18/B-19，按用户「继续推进边界收口」落地 inet 分散 iov `recvmsg`/`recvmmsg` 过滤与 UDS `SO_ATTACH_BPF`/`SO_DETACH_BPF`、SCM_RIGHTS 过滤先后语义；施工编排见 [bpf-boundary-closure-project.md](./bpf-boundary-closure-project.md)。
  - 方案：`functions/net/syscall.rs` 新增 `recvmsg_filtered`（多段 iov 连续逻辑缓冲、容量上限 4096、verdict 0 丢弃续收、正数截断后跨 iov 落位、零长度 iov 跳过、不回写 `msg_name`/`msg_flags`），`recvmmsg` 逐 entry 复用；`functions/net/unix.rs` 在 UDS 槽位保存 `Option<Arc<BpfProg>>`，新增 `uds_attach_bpf`/`uds_detach_bpf`，接收策略改为「UDS 锁内单次出队 + 锁外过滤循环」，dgram/stream 各按契约过滤并在丢弃时释放随行 `SCM_RIGHTS`，过滤器先于控制消息安装；`setsockopt_bpf_filter` 放开 UDS 分支并保持 `SYSTEM_CAP_BPF` 与 `SocketFilter` 校验；新增宿主 UDS 过滤回归、源码形状契约与 QEMU 双架构 UDS/SCM_RIGHTS 探针断言。
  - 状态：[X]
  - 详情：实现见 [src/kernel/functions/net/syscall.rs](../../src/kernel/functions/net/syscall.rs)（`recvmsg_filtered`、`setsockopt_bpf_filter`、`SocketObject::{attach,detach}_bpf_filter`）、[src/kernel/functions/net/unix.rs](../../src/kernel/functions/net/unix.rs)（`UnixSocket.filter`、`uds_attach_bpf`、`uds_detach_bpf`、`uds_recv_stream_with_fds`/`uds_recvfrom_with_fds` 过滤循环）、[src/user/lib/src/sys/mod.rs](../../src/user/lib/src/sys/mod.rs)（导出 `SO_ATTACH_BPF`/`SO_DETACH_BPF`）。回归锁：[bpf_uapi_abi_test.rs](../../host-tests/tests/bpf_uapi_abi_test.rs)（20 例，新增 `uds_socket_filter_applies_to_dgram_stream_and_detach`）、[bpf_verifier_types_shape_test.rs](../../host-tests/tests/bpf_verifier_types_shape_test.rs)（8 例，更新 B-18/B-19 源码契约）；QEMU 探针 [bpf_probe.rs](../../src/user/init-test/src/bpf_probe.rs) 追加 `[BPF] PASS: uds_socket_filter_recvmsg_scm`（dgram drop/trunc2/零长度 iov 多段 recvmsg/detach 与 stream SCM_RIGHTS 过滤丢弃/接受），[qemu_bpf_probe_test.sh](../../scripts/qemu_bpf_probe_test.sh) 等待三个 PASS 标记。决策记录见 `DECISION-BPF-11`；B-18/B-19 由 `[]` 转为 `[X]`。

### B-01 方案对比（已拍板：方案 A）

- **方案 A：对齐 Linux `bpf(2)` UAPI**
  - 描述：保留 `SYS_BPF` 及其 Linux 编号语义，命令号/枚举值/`union bpf_attr` 字段偏移/对齐与 Linux 对齐；`BPF_MAP_CREATE`/`BPF_PROG_LOAD` 返回进程 fd（进入 fd 表，`close` 释放对象引用，支持 `dup`/继承语义）；helper 编号与 Linux `bpf_func_id` 对齐。首期只实现明确列出的 map/prog 类型与 helper 子集，其余类型/命令/flag 在入口 fail-closed 返回 `-EINVAL` 或 `-EOPNOTSUPP`，不得把不支持的 Linux 枚举静默映射到别的类型。
  - 方案：`BpfMapType` 对齐 Linux 值（如 `HASH=1`、`ARRAY=2`、`PROG_ARRAY=3`、`PERF_EVENT_ARRAY=4`、`PERCPU_HASH=5`、`PERCPU_ARRAY=6`），`BpfProgType` 对齐 Linux 值（`SOCKET_FILTER=1`、`KPROBE=2`、`SCHED_CLS=3`、`SCHED_ACT=4`、`TRACEPOINT=5`）；`union bpf_attr` 按字段偏移解析并检查尾部零/长度；`BPF_MAP_CREATE`/`BPF_PROG_LOAD` 等返回真实 fd，`bpf_map_*`/`bpf_prog_*` 通过 fd 查找对象；实现 `BPF_OBJ_GET_INFO_BY_FD` 的最小元数据面，日志字段按 `BPF_PROG_LOAD` 的 `log_level`/`log_size`/`log_buf` 处理。
  - 优点：可直接对接 libbpf/bpftool 及真实 eBPF 用户态工具链；与 Edgine 既有 Linux syscall 编号、DRM/input/network 等 UAPI 对齐方向一致；用户态无需自研专用加载器；未来扩展新 prog type/helper 无需改 ABI 形态。
  - 缺点：范围更大，需精确处理 `union bpf_attr` 布局、fd 表接入、错误码、helper ID 与 verifier log；不支持的 Linux 命令必须显式拒绝并补负测试，避免「表面兼容、实际误映射」；需要跟踪选定 Linux UAPI 版本的字段集合。
  - 适用：目标是运行真实 Linux eBPF 工具链/程序，或把 BPF 作为长期 Linux 兼容子系统。
  - 状态：[X] 已采用（用户拍板方案 A）
- **方案 B：收口为 Edgine 私有 ABI**
  - 描述：不再 emulate Linux `bpf(2)`：改用 `PRIVATE_BASE` 段的私有 syscall 号（或独立 `sys_bpf_private` 入口），定义 Edgine 自己的命令号、枚举、attr 布局与 helper 命名；入口拒绝未知类型/命令；文档明确声明「不接受 Linux bpf(2) 程序」。对象可保留全局 handle（但必须明确不是 fd、禁止 `close`/`dup`/`SCM_RIGHTS` 预期）或自定义句柄模型。
  - 方案：从 `SYS_BPF` 移除 Linux 兼容分支或改接私有号；枚举值重新编号并在 `edgine-abi` 单源导出；attr 改为固定结构/版本化的小型 ABI（仍做长度与尾部检查）；`BPF_MAP_CREATE`/`BPF_PROG_LOAD` 返回私有 handle 并补所有权/回收；只实现内部需要的 map/prog 类型与 helper，PerCpu* 等未实现类型在入口拒绝而不是退化。
  - 优点：范围小，可围绕 framekernel 调试探针定制最小契约；无需对齐 Linux 数百个枚举/helper/attr 细节；私有编号空间避免与 Linux syscall 语义混淆。
  - 缺点：放弃 libbpf/bpftool/真实 eBPF 程序兼容；需要自建用户态库/docs 与后续迁移成本；与 Edgine 当前 Linux 兼容主线不一致；一旦以后转向 Linux ABI，命令号/attr/枚举/fd 语义都要推翻重来。
  - 适用：目标仅是内核内部调试/诊断探针，且确认不需要 Linux eBPF 生态兼容。
  - 状态：[~] 未采用（用户放弃方案 B）
- **推荐：方案 A（Linux UAPI 对齐，首期限定支持子集并显式拒绝其余项）**
  - 描述：Edgine 已把 Linux syscall 编号与 UAPI 作为主要兼容面（system call、DRM legacy、evdev、socket 等），BPF 作为可被用户态程序调用的调试/过滤机制，采用私有 ABI 会在未来引入第二次迁移；选 A 后以「先支持最小闭环、未知项 fail-closed」控制范围，不宣称首期兼容全部 Linux eBPF 特性。
  - 方案：用户拍板后先做 BPF-1 的 B-01/B-04，再按 BPF-2→BPF-6 顺序推进，每批以一个可独立回滚的提交收口。
  - 状态：[X] 已采纳

### 非目标与后置边界

- **B-16 JIT**
  - 描述：保持解释器为正确性基线，JIT 另立项；JIT 不得绕过 verifier 与指令预算。
  - 方案：本工程只做解释器与验证器；JIT 需先锁定位/边界契约和架构代码生成验收。
  - 状态：[~]
- **完整 Linux BPF 全特性集合**
  - 描述：不承诺首期支持全部 Linux map/prog 类型、BTF、CO-RE、ringbuf/perf event、sleepable/原子指令全集或内核 tracing 全挂载面。
  - 方案：按 B-01 结论建立明确支持矩阵；未支持项必须显式拒绝并登记边界，不静默退化。
  - 状态：[~]
- **非 BPF 的 seccomp cBPF**
  - 描述：seccomp 的 cBPF 解析/执行是独立既有路径，不在本工程改写。
  - 方案：仅共享必要常量时经 ABI 单源引用，不改 seccomp 语义。
  - 状态：[~]

### 待办

- **BPF-0：计划册与台账登记**
  - 描述：新增本册并回链 [unimplemented-unwired-register.md](./unimplemented-unwired-register.md)、[progress-active-tasks.md](./progress-active-tasks.md)；冻结阶段顺序与 B-01 决策入口。
  - 方案：本册落盘，台账 BPF 关联补本册链接；B-01 决策前不改代码。
  - 状态：[X]
- **BPF-1：ABI/UAPI 与对象模型（B-01、B-04）**
  - 描述：按 B-01 结论统一命令号、枚举、attr 布局、helper 编号和错误码；把对象从全局编号改为方案要求的进程 FD/私有 handle 语义，补 `close`、引用计数、失败回滚与跨进程隔离。
  - 方案：已落地 `edgine-abi::bpf` 单源常量/attr 偏移/`BpfMapInfo`/`BpfProgInfo` 布局，`BpfSubsystem` 拆除全局 map/prog 表与全局 fd，functions 层 `bpf_syscall` 解析 `union bpf_attr` 并接入当前进程 fd 表（`BpfMapFile`/`BpfProgFile`）；支持 Hash/Array map 与 SocketFilter/Kprobe/Tracepoint 程序类型，未支持命令返回 `EOPNOTSUPP`、未知命令/非法字段 fail-closed；新增 `host-tests/tests/bpf_uapi_abi_test.rs` 覆盖常量布局、fd 生命周期/`dup`/`close`/跨进程隔离、info 截断与负路径。
  - 状态：[X]
- **BPF-2：权限门与配额（B-05、B-09）**
  - 描述：限制 `sys_bpf` 调用权限并校验 map 参数与内存上限；补无权限 `EPERM`、跨进程访问拒绝、上限边界与分配失败 `ENOMEM` 测试。
  - 方案：已落地 `SYSTEM_CAP_BPF` 专用能力位入口门（未授权统一 `EPERM`，权限门先于命令解析）；集中定义 key/value/entries/单 map 内存预算常量，Array key_size 仅允许 1/2/4/8；创建/更新/读取路径的可失败分配转 `ENOMEM`，不 panic。回归锁覆盖无能力拒绝、授权放行、零值、上限、上限+1、Array 非标准 key、内存预算超限与上限边界。
  - 状态：[X]
  - 详情：能力位见 `src/kernel/privileged/sgeg/capability.rs`；配额与分配见 `src/kernel/privileged/debug/ebpf.rs` / `src/kernel/functions/debug/ebpf.rs`；回归锁 `host-tests/tests/bpf_uapi_abi_test.rs`（8 例）。
- **BPF-3：验证器完整性（B-10、B-12、B-14）**
  - 描述：CFG 工作队列 + 状态合流；修正 `LD_IMM64`/ctx 校验；`STX ATOMIC` 明确实现或拒绝；补 branch-uninit、指针 provenance、64 位常量、原子负测试。
  - 方案：在 `ebpf_verifier.rs` 扩展 `RegState` 传播与合流规则，限制路径/指令分析资源；运行时仍保留纵深边界校验；测试覆盖每条新拒绝路径。
  - 状态：[X]
  - 详情：CFG/合流与资源预算、`LD_IMM64` 高位常量建模、`LD_ABS/LD_IND` 过渡期拒绝、`STX ATOMIC` 验证器拒绝 + 解释器纵深不降级、ctx 只读、EXIT R0 标量校验均已落地；单测 `ebpf_verifier.rs` 50 例 + `bpf_uapi_abi_test.rs` 9 例。
- **BPF-4：运行时预算与解释器（B-11、B-13、B-15 基础）**
  - 描述：解释器加 fuel/指令预算；`LD_ABS/LD_IND` 做有界 packet 读取；helper 时间/返回语义修正并补按类型签名。
  - 方案：`BpfInterpreter::run` 累计指令计数，超限返回错误；`BpfCtx` 提供 packet 数据/长度边界；`KTIME_GET_NS` 使用纳秒时钟换算；`TRACE_PRINTK` 明确返回与日志语义；补长循环、越界包读、helper 指针边界测试。
  - 状态：[X]
  - 详情：`BPF_MAX_EXEC_INSNS` 运行时预算与 `BpfRunError`、SocketFilter `LD_ABS/IND` 有界大端读取（越界返回 0、R1..R5 scratch）、`KTIME_GET_NS` 系统 uptime 纳秒、`TRACE_PRINTK` ftrace marker 返回 0、helper CALL 编码限制与 R1..R5 失效规则均已落地；7 个验证器新/改测试、4 个解释器新测试、host 1 个新测试与 1 个形状锁覆盖，`DECISION-BPF-04` 记录契约。
- **BPF-5：Map 语义（B-06、B-07、B-08）**
  - 描述：Per-CPU map 实现；update flags 条件更新；map value 指针语义与失效规则按 Linux ABI 落位。
  - 方案：已实现 PerCpuHash/PerCpuArray 独立 CPU 槽与全 CPU 用户态缓冲；`BPF_ANY`/`BPF_NOEXIST`/`BPF_EXIST` 在 privileged 侧统一校验并返回 `EEXIST`/`ENOENT`/`EINVAL`；验证器以 `MapValuePtr`/`MapValuePtrOrNull` + `map_id` 跟踪 provenance，要求空检查与 value 边界，lookup/update/delete 使旧指针失效；解释器以有界快照 arena 承载指针语义并通过代际校验写穿，不暴露裸内核地址。
  - 状态：[X]
  - 详情：代码与回归锁见上条 BPF-5 详情；决策契约见 `DECISION-BPF-05`。
- **BPF-6：挂载/执行闭环（B-02、B-03、B-15 按类型补全）**
  - 描述：实现最小 `BPF_PROG_TEST_RUN` 与 SocketFilter 挂载点；未实现的 Kprobe/Tracepoint 在加载或挂载入口诚实拒绝；补加载→执行→retval→卸载全链测试。
  - 方案：已把 `prog_run` 接入 `BPF_PROG_TEST_RUN`，在 SocketFile/recvfrom 接收路径接入 SO_ATTACH_BPF/SO_DETACH_BPF 挂载的实时代码；验证器按 prog type 校验 `__sk_buff.len` ctx 与 helper 白名单；仅 SocketFilter 开放 `prog_load`。
  - 状态：[X]
  - 详情：回归锁见 `host-tests/tests/bpf_uapi_abi_test.rs`（新增 `bpf_prog_test_run_executes_and_reports_contracts`、`bpf_prog_test_run_fail_closed_contracts`、`bpf_prog_test_run_pid_tgid_helper`、`bpf_prog_test_run_pins_maps_after_fd_close`、`socket_file_attaches_filters_and_filters_packets`，共 17 例）与 `host-tests/tests/bpf_verifier_types_shape_test.rs`（新增 `bpf6_prog_type_ctx_helper_and_socket_mount_contracts`，共 7 例）；契约见 `DECISION-BPF-06`。
- **BPF-7：日志/可观测性与收口（B-17）**
  - 描述：`BPF_PROG_LOAD` 解析 name/license/log_level/log_size/log_buf，验证失败回写 verifier log；补用户态最小探针、双架构 QEMU 验收、宿主形状锁与文档/台账同步。
  - 方案：日志写入走用户指针校验路径；新增探针输出明确 `[BPF]` 判定标记；收口时逐条勾掉 B-01..B-17 并给出代码、测试、文档三面证据。
  - 状态：[X]
  - 详情：代码、宿主契约锁、用户态探针、双架构 QEMU 腿与文档证据见上条 BPF-7 详情；`DECISION-BPF-07` 记录日志级别/截断/错误码契约；B-01..B-14、B-17 已关闭，B-15（完整 helper 集）与 B-16（JIT）保持 `[~]` 后置边界，BPF-8 见下条（已收口）。
- **BPF-8：对象持久引用与跨进程传递（BPF_OBJ_PIN / BPF_OBJ_GET / SCM_RIGHTS）**
  - 描述：承接用户批注「安排进工程」；补齐 `BPF_OBJ_PIN`/`BPF_OBJ_GET` 未实现边界与 BPF fd 跨进程 passing 的专项验收。
  - 方案：按 Linux `union bpf_attr` 补齐 ABI 单源常量与字段，落地 bpffs 最小子集与 `BPF_OBJ_PIN`/`BPF_OBJ_GET`，并用宿主回归锁与双架构 QEMU 探针验证 pin/get/unpin、引用回收、SCM_RIGHTS 跨进程共享及无能力身份 `EPERM`。
  - 状态：[X]
  - 详情：代码、宿主契约锁、用户态探针、双架构 QEMU 腿与文档证据见上条 BPF-8 详情；`DECISION-BPF-08` 记录 bpffs 最小语义、错误码与边界，台账 B-25 登记 bpffs 最小子集边界；BPF-0..BPF-8 全部收口。BPF-9 已在 [bpf-boundary-closure-project.md](./bpf-boundary-closure-project.md) 收口 B-25a（bpffs 每挂载实例与命名空间隔离），本册 BPF-8 的「全局静态 pin 表」描述为历史基线。

### BPF-6 边界记账（B-18..B-24）

> BPF-6 收口后仍保留的**显式拒绝边界**登记在 [unimplemented-unwired-register.md](./unimplemented-unwired-register.md) 的 B-18..B-24，不另造第二份缺口清单。共同原则：未实现前全部 fail-closed，不把未实现语义伪装成成功；这些条目是**后置记账**，不阻塞后续批次。B-18/B-19 已由 BPF-11 关闭，其余仍挂账。

| 编号 | 边界 | 当前行为 | 性质 / 依赖 | 关闭出口 |
| --- | --- | --- | --- | --- |
| B-18 | `recvmsg`/`recvmmsg` 分散 iov 过滤 | 已关闭（BPF-11）；`recvmsg_filtered` 连续缓冲过滤并跨 iov 落位 | 已定义多 iov verdict/截断/零长度/`MSG_TRUNC` 契约 | 已完成 |
| B-19 | UDS `SO_ATTACH_BPF` 与过滤执行 | 已关闭（BPF-11）；UDS attach/detach 与全接收入口过滤，`SCM_RIGHTS` 先过滤后安装 | 已定义 dgram/stream 过滤与凭据/句柄先后契约 | 已完成 |
| B-20 | `BPF_PROG_TEST_RUN` 多轮/批量运行 | `repeat>1` 返回 `EOPNOTSUPP`；`flags`/`cpu`/`batch_size` 必须为 0 | BPF 内部可补；缺多轮统计与 per-CPU 上下文契约 | 对齐 Linux repeat/batch 语义并补测试 |
| B-21 | Kprobe/Tracepoint 程序类型与探针框架 | 加载入口与验证器显式 `EOPNOTSUPP` | 依赖缺失子系统（探针/追踪框架、`pt_regs`/tracepoint 上下文） | 独立探针子系统落地后按 prog type 开放 |
| B-22 | `BPF_PROG_ATTACH/DETACH` 真实挂载目标 | 命令显式 `EOPNOTSUPP` | 依赖缺失子系统（cgroup/LSM 执行钩子）；不映射到 socket | cgroup/LSM 钩子落地后按真实目标实现 |
| B-23 | `PROG_ARRAY` map 与 `bpf_tail_call` | map 创建与 helper 调用均拒绝 | 依赖 prog 引用 map、尾调用跳转与递归上限 | 先落 `PROG_ARRAY` 再有界实现 `tail_call` |
| B-24 | `PERF_EVENT_ARRAY`/`RINGBUF` map 与输出 helper | map 创建与 helper 调用均 fail-closed | 依赖 perf event 与 ringbuf 基础设施 | 落地对应 map/缓冲区协议后开放 helper |

- **B-15 剩余 helper 集**：继续由 B-15（`[~]`）总账跟踪；`bpf_get_current_comm` 可独立补齐，`bpf_probe_read*` 随 B-21、`bpf_tail_call` 随 B-23、`bpf_perf_event_output`/`bpf_ringbuf_output` 随 B-24。
- **状态**：B-18/B-19 已由 BPF-11 关闭（`[X]`）；B-20..B-24 仍为 `[]`（已登记、未关闭）；关闭时须同时回填代码、测试与文档契约三面证据，并同步本表与台账。

### 决策记录

- **DECISION-BPF-01：B-01 ABI 路线（已拍板方案 A）**
  - 描述：用户选定方案 A：对齐 Linux `bpf(2)` UAPI，命令号/枚举/attr/helper 编号与 `edgine-abi::bpf` 单源一致，map/prog 进入真实进程 fd 表并支持 `close`/`dup`/跨进程隔离；首期只支持 Hash/Array map、SocketFilter/Kprobe/Tracepoint 程序类型与最小命令子集，未支持项显式拒绝且不静默降级。放弃方案 B（Edgine 私有 ABI）。
  - 方案：决策与实现证据同步 [unimplemented-unwired-register.md](./unimplemented-unwired-register.md) B-01/B-04；代码落在 `src/rust/edgine-abi/src/bpf.rs`、`src/kernel/privileged/debug/ebpf.rs`、`src/kernel/functions/debug/ebpf.rs`；回归锁见 `host-tests/tests/bpf_uapi_abi_test.rs`。
  - 状态：[X]
- **DECISION-BPF-02：BPF 权限门采用专用 `SYSTEM_CAP_BPF` 与集中配额**
  - 描述：BPF 权限不复用 `CAP_SYS_ADMIN`、不以 UID/root 代替，采用 SYSTEM 域 bit11 `SYSTEM_CAP_BPF`；无此位统一 `EPERM`，bootstrap PWM 0 恒有。配额采用固定保守常量（key 512 B / value 4096 B / entries 65536 / 单 map 4 MiB 估算预算），不对架构做动态浮动；越界 `EINVAL`，预算或分配失败 `ENOMEM`。
  - 方案：实现落在 `src/kernel/privileged/sgeg/capability.rs`、`src/kernel/privileged/debug/ebpf.rs`、`src/kernel/functions/debug/ebpf.rs`；验收锁见 `host-tests/tests/bpf_uapi_abi_test.rs` 的权限门与配额用例；后续 BPF-5 Per-CPU map 复用同一配额入口。
  - 状态：[X]
- **DECISION-BPF-03：BPF-3 过渡期 fail-closed 边界（`STX ATOMIC` 与 `LD_ABS/LD_IND`）**
  - 描述：解释器尚未实现原子操作与 packet 读取，BPF-3 在验证器统一拒绝 `STX | ATOMIC` 与 `LD_ABS/LD_IND`，并拒绝未知 LD 操作码；`STX ATOMIC` 同时在解释器 `exec_st` 保留纵深拒绝，不静默退化为普通 store。ctx 写入同样在验证器拒绝（上下文数据只读）。待 BPF-4 补齐有界 packet 读取与预算语义后再放开 `LD_ABS/LD_IND`；原子语义若后续需要，需单独设计并补原子性测试。
  - 方案：判定集中在 `src/kernel/functions/debug/ebpf_verifier.rs` 的 `verify_ld`/`verify_store`，解释器防线在 `src/kernel/privileged/debug/ebpf.rs` 的 `exec_st`；回归锁覆盖验证器拒绝与 `BPF_PROG_LOAD` 端到端 `EINVAL`，高位 `LD_IMM64` 正例保持可加载。
  - 状态：[X]
- **DECISION-BPF-04：BPF-4 运行时预算、packet LD 与 helper 契约**
  - 描述：运行时采用每程序执行的指令 fuel 预算 `BPF_MAX_EXEC_INSNS = 1_000_000`，超限返回 `BpfRunError::InstructionBudgetExceeded`，不依赖验证器证明循环上界。`LD_ABS/LD_IND` 仅允许 SocketFilter，按 Linux legacy packet access 契约：`dst=R0`、`off=0`、`LD_ABS` `src=0`、`LD_IND` 索引为已初始化标量；支持 B/H/W/DW，按 `ctx.data` 有界读取并以网络字节序转 u64，越界返回 0；R1..R5 scratch 在验证器标未初始化并在解释器清零，R6..R9 保留。`KTIME_GET_NS` 返回系统 monotonic uptime 纳秒。`TRACE_PRINTK` 明确为 ftrace marker：校验格式串指针与 256 字节上限，记录 `(fmt_len, arg1)`，成功返回 0，越界/超长返回 `-EINVAL`；未知 helper 同样 `-EINVAL`。`CALL` 仅支持标准 helper 编码（dst=0/src=0/off=0），BPF-to-BPF 伪调用显式拒绝。
  - 方案：实现落在 `src/kernel/privileged/debug/ebpf.rs` 与 `src/kernel/functions/debug/ebpf_verifier.rs`；验证器单测、解释器单测、`bpf_uapi_abi_test.rs` 与 `bpf_verifier_types_shape_test.rs` 形状锁锁定上述边界；后续 BPF-6 在挂载/执行闭环中按 prog type 扩展 helper。
  - 状态：[X]

- **DECISION-BPF-05：BPF-5 Map 语义、更新 flags 与 MapValuePtr 生命周期**
  - 描述：Per-CPU map 按 Linux ABI 实现为每 CPU 独立 value 槽，用户态 buffer 步长固定为 `round_up(value_size, 8)` 并覆盖 `smp::get_cpu_count().max(1)` 个槽（查询/更新全 CPU 缓冲，空洞补 0）；`BPF_NOEXIST` 冲突返回 `-EEXIST`、`BPF_EXIST` 缺失返回 `-ENOENT`、未知 flags 返回 `-EINVAL`。map lookup helper 返回可空 `MapValuePtrOrNull`，验证器绑定 `map_id`/map 元数据并要求 64 位 `JEQ/JNE imm=0` 空检查后才能 LDX/STX 或传给 helper；指针边界按 `value_size` 校验，同 map 的 update/delete/lookup 使旧指针失效，指针类型不与标量/栈/ctx 互冒充。运行时以 `BpfMapValueArena` 快照代替裸指针解引用（上限 `BPF_MAX_MAP_VALUE_SNAPSHOTS = 16`），STX 经 `commit_value_at_generation` 在代际匹配时写穿，过期/越界 fail-closed。
  - 方案：实现落在 `src/kernel/privileged/debug/ebpf.rs`（Per-CPU 数据面、flags、代际、arena、解释器 LDX/STX 与 helper）与 `src/kernel/functions/debug/ebpf_verifier.rs`（`MapValuePtr` 验证与失效规则）；syscall 层 `src/kernel/functions/debug/ebpf.rs` 组装 `BpfMapMeta` 并通过 `prog_load_with_maps` 传入验证器；新增 `BPF_MAP.bpf_map_inner` 具名叶锁类（层级 14）以纳入静态锁序与 lockdep。回归锁：priv 单测 14 例、验证器单测 57 例、`bpf_uapi_abi_test.rs` 12 例、`bpf_verifier_types_shape_test.rs` 6 例；后续 BPF-6/BPF-7/BPF-8 分别处理挂载执行、verifier log 与 `BPF_OBJ_GET/PIN`。
  - 状态：[X]
- **DECISION-BPF-06：BPF-6 SocketFilter 挂载/执行闭环与按 prog type 的校验边界**
  - 描述：① Linux SocketFilter eBPF 挂载 ABI 使用 `setsockopt(SO_ATTACH_BPF)`/`SO_DETACH_BPF`，不把 `BPF_PROG_ATTACH/DETACH` 自造映射到 socket；`BPF_PROG_ATTACH/DETACH` 在未实现 cgroup/LSM 等真实目标前保持 `EOPNOTSUPP`。② 仅 `BPF_PROG_TYPE_SOCKET_FILTER` 可加载，Kprobe/Tracepoint 加载入口显式 `EOPNOTSUPP`；SocketFilter 上下文只开放 `__sk_buff.len`（偏移 0、宽度 4），helper 白名单按 prog type 解析，当前 SocketFilter 允许既有 6 个 helper 加 `bpf_get_current_pid_tgid`，其余 fail-closed。③ 程序加载时把当前进程 fd 表中的 `Arc<BpfMap>` 钉进 `BpfProg`，`prog_run` 只走钉住表，关闭原 map fd 后程序仍可执行且不受 fd 复用影响。④ `BPF_PROG_TEST_RUN` 支持最小报文/ctx 输入输出与 `retval`/`duration` 回写；`repeat` 仅 0/1、报文上限 65535、ctx 输入必须 68 字节并强制回写 len，容量不足 `ENOSPC`，执行失败 fail-closed `EINVAL`。⑤ SocketFilter 在 `SocketFile::read_at` 与 inet `recvfrom` 接收路径执行：verdict 0 丢弃、正数按原长度截断、运行错误 `EINVAL`；inet `recvmsg` 在已挂过滤器时显式 `EOPNOTSUPP` 防旁路，待实现分散 iov 过滤后再开放。⑥ 新增 `SOCKET_FILE.socket_bpf_filter` 具名锁类（层级 14 独立叶锁，锁内只替换/克隆 Arc，BPF 执行在锁外），同步锁序单源与人读文档。
  - 方案：实现落在 `edgine-abi`（BPF TEST_RUN attr/ctx 常量、SO_ATTACH/DETACH_BPF）、`privileged/debug/ebpf.rs`（map 钉住、ctx_data/packet 分离、`prog_run`、helper 14）、`functions/debug/ebpf.rs`（TEST_RUN 命令、ctx 构造、统一 `apply_socket_filter`）、`functions/debug/ebpf_verifier.rs`（prog type 门、ctx 布局、按类型 helper 白名单）、`functions/net/socket_file.rs`、`functions/net/syscall.rs`、`privileged/net/syscall.rs`（内核缓冲接收包装）。测试：`bpf_uapi_abi_test.rs` 17 例、`bpf_verifier_types_shape_test.rs` 7 例、内核 host 全量回归；边界项（Kprobe/Tracepoint 挂载、BPF_PROG_ATTACH、recvmsg iov 过滤、UDS attach、TEST_RUN repeat>1、`PROG_ARRAY`/tail_call、perf/ringbuf 输出、B-15 完整 helper 集）已在「BPF-6 边界记账」与台账 B-18..B-24 登记。
  - 状态：[X]
- **DECISION-BPF-07：BPF-7 verifier log 级别、截断与错误码契约**
  - 描述：① `BPF_PROG_LOAD` 解析 `log_level`/`log_size`/`log_buf`；`log_level==0` 时后两者必须为 0（否则 `EINVAL`）；仅支持 `BPF_LOG_LEVEL1`，合法但未实现的 `BPF_LOG_LEVEL2`/`BPF_LOG_STATS`/`BPF_LOG_FIXED` 及其组合返回 `EOPNOTSUPP`，未知位/矛盾组合/level1 缺 `log_buf` 或 `log_size` 返回 `EINVAL`。② 日志回写走 `bpf_copy_out` 用户指针校验路径，非法用户缓冲 `EFAULT`；日志写入失败按加载失败 fail-closed，不安装 fd；写入量为 `min(message.len(), log_size-1)` 并追加 NUL，缓冲区不足时截断但不改变验证结果 errno（不引入 `ENOSPC`），验证失败保留原 errno，验证成功写入确定性摘要 `verified: insns=N\n`。③ `BpfLoadError` 在 privileged 加载链携带 `verifier_log`，functions 层只负责 ABI 校验与用户回写，验证器仍不感知用户指针。④ 用户态最小探针固定输出 `[BPF] PASS: create_load_execute_close_chain` / `[BPF] FAIL: <step>`，双架构 QEMU 脚本不依赖 gfx；探针在关闭 prog fd 后回查 `OBJ_GET_INFO_BY_FD` 断言 `-EBADF`，并显式关闭 map fd。
  - 方案：ABI 常量见 `edgine-abi::bpf`；校验/回写见 `src/kernel/functions/debug/ebpf.rs` 的 `parse_prog_load_log`/`write_prog_load_log`/`prog_load_success_log`；错误携带见 `src/kernel/privileged/debug/ebpf.rs` 的 `BpfLoadError`；用户态封装与探针见 `src/user/lib/src/sys/bpf.rs`、`src/user/init-test/src/bpf_probe.rs`；双架构 QEMU 与门禁见 `scripts/qemu_bpf_probe_test.sh`、`ci/audit.sh`；回归锁见 `host-tests/tests/bpf_uapi_abi_test.rs`（19 例）与 `bpf_verifier_types_shape_test.rs`（8 例）。
  - 状态：[X]

- **DECISION-BPF-08：BPF-8 bpffs 最小子集、错误码与跨进程对象权限契约**
  - 描述：① `BPF_OBJ_PIN`/`BPF_OBJ_GET` 对齐 Linux 命令号与 `union bpf_attr` 偏移：PIN 最小 16 字节、`pathname`/`bpf_fd`/`file_flags`，GET 最小 16 字节、`pathname`/`file_flags`，尾部未使用字节须全 0；空路径/非法 UTF-8/未知 flags/同时设 `BPF_F_RDONLY|BPF_F_WRONLY` 返回 `EINVAL`，任一已知只读/只写位返回 `EOPNOTSUPP`，NULL pathname `EFAULT`。② 路径必须落在当前挂载表中 `FsType::BpfFs` 挂载内，未挂载或落在其他文件系统返回 `EINVAL`；pin 目标必须是当前进程 fd 表中的 BPF map/prog，否则 `EBADF`；重复 pin `EEXIST`，父目录缺失 `ENOENT`，父节点为 pin 叶节点 `ENOTDIR`，根/目录 `EISDIR`，pin 表满 `ENOSPC`；GET 从 pin 重建对象 fd，unpin 后 `ENOENT`。③ bpffs 状态为全局目录表 + pin 表（各 256 项），pin 持 `Arc<BpfMap>`/`Arc<BpfProg>` 强引用，原 fd 关闭不影响 pin；目录/取消 pin/删目录要求 `SYSTEM_CAP_BPF` 且经 `fs::authorize` 出口；bpffs 仅承载 pin 路径对象，其余文件操作显式 `EOPNOTSUPP`；多 bpffs 挂载共享同一 pin 命名空间，仅在无 bpffs 挂载时重新挂载清残留状态（登记 B-25）。④ fd 经 UDS `SCM_RIGHTS` 传递共享同一对象且接收方仍受 `SYSTEM_CAP_BPF` 权限门约束；非法 fd 发送失败不污染队列，`MSG_CTRUNC` 截断不交付/泄漏 fd。⑤ 用户态探针固定追加 `[BPF] PASS: obj_pin_get_scm_rights`，双架构 QEMU 脚本须同时看到 BPF-7 与 BPF-8 两个 PASS 标记。
  - 方案：ABI 见 `edgine-abi::bpf`；bpffs 见 `src/kernel/functions/fs/bpffs.rs`、`fs/vfs_types.rs`、`fs/mod.rs`、`fs/vfs_mount.rs` 与 `fs/authorize.rs::require_system_bpf`；命令见 `src/kernel/functions/debug/ebpf.rs`；用户封装/探针见 `src/user/lib/src/sys/process.rs::auth_create`、`src/user/init-test/src/bpf_probe.rs`；门禁见 `scripts/qemu_bpf_probe_test.sh`；回归锁见 `host-tests/tests/bpf_obj_pin_get_test.rs`（7 例）与 `sgeg_login_arg_order_test::generated_pwm_is_positive_and_salt_fallback_is_overflow_free`；边界台账 B-25。
  - 状态：[X]

- **DECISION-BPF-09：bpffs 每挂载 superblock 状态、命名空间共享与卸载回收契约**
  - 描述：① 每次 `mount("bpffs")` 创建独立 `BpfFs` 实例（空目录表 + 空 pin 表），注册表 `BPFFS_FS` 仅作注册模板，不承载挂载状态；同命名空间内多次挂载的目录/ pin 表与配额完全隔离。② `VFS_MANAGER.clone_mount_namespace` 与 `unshare(CLONE_NEWNS)` 复制挂载表里的 `Arc<dyn FileSystem>`，克隆命名空间共享同一 bpffs superblock 状态（遵循 Linux 挂载命名空间克隆语义）；子命名空间卸载 bpffs 只移除本命名空间挂载引用，父命名空间 pin 继续存活；子命名空间同路径重新挂载创建新实例，不继承父实例同路径 pin。③ 卸载槽位清空 `MountFsRef` 并释放 `Arc`；最后一个挂载引用（含克隆命名空间/挂载快照）释放后 `BpfFs` 析构，pin 持有的 `Arc<BpfMap>`/`Arc<BpfProg>` 随之释放，不依赖全局 `fs_init` 清残留。④ `BPF_OBJ_PIN/GET` 通过路径解析返回的挂载绑定分派 `fs_bpf_pin`/`fs_bpf_get`，不再直调全局静态函数；卸载后路径不再属于 bpffs 返回 `EINVAL`，新实例缺路径返回 `ENOENT`，既有权限门/错误码/配额语义不变。⑤ 每实例目录/pin 锁具名为 `BPFFS_STATE.bpffs_state`（层级 11 具名叶锁，`IrqSpinLock::named_lazy`），持锁只访问实例内 BTreeMap/BTreeSet 与克隆 Arc；`scripts/lock_class_order.json` 由 symbol 锚改为 lockdep 锚并同步 `docs/explain/ref-lock-order.md`。
  - 方案：实现见 `functions/fs/{vfs_types,vfs_manager,vfs_mount,bpffs}.rs`、`functions/debug/ebpf.rs`、`functions/fs/{xattr,overlayfs,handle}.rs`；回归锁见 `host-tests/tests/bpf_obj_pin_get_test.rs`（7 例）与新增 `host-tests/tests/bpf_bpffs_isolation_test.rs`（2 例）；QEMU 探针 `src/user/init-test/src/bpf_probe.rs` 增加第二 bpffs 挂载 `/sys/fs/bpf2` 的跨实例隔离/同对象双 pin 断言；B-25 剩余对象文件 flags 与普通文件视图继续挂账（已由 BPF-10 收口，见上条 BPF-10 与 `DECISION-BPF-10`）。详细编排见 [bpf-boundary-closure-project.md](./bpf-boundary-closure-project.md)。
  - 状态：[X]

- **DECISION-BPF-10：bpffs 普通文件视图、元数据操作与对象文件访问模式契约**
  - 描述：① 普通文件视图：目录只能 `open(RDONLY)` 并 `readdir`（名称排序、offset 为条目序号，越界 next_offset=0；目录 read/write/truncate/seek `IsDirectory`）；pinned map 普通 `open`/`read` 返回有界 `debug_dump` 只读调试文本（固定两行 `WARNING` 头、map 头与 Hash/Array/PerCpuHash/PerCpuArray 条目，总长上限 64 KiB 含 `# truncated\n` 预留，格式非稳定 ABI）；pinned prog 普通 `open` 返回 `EIO`；`open(TRUNC|APPEND)` `NotSupported`；map 文件无写权限 `write`/`truncate` `BadFd`、有写权限 `NotSupported`；`seek(Set|Cur)` 支持、`End` `NotSupported`；旧句柄入口 `fs_close/fs_read/fs_write/fs_readdir/fs_seek` 保持 `NotSupported`。② 元数据与路径：`BpfFsState` 记录根/目录/pin 元数据（根属主 0、默认目录 `0755`、pin `0600`、pin 属主为 `BPF_OBJ_PIN` 主体）；`chmod`/`chown`/`rename` 要求 `SYSTEM_CAP_BPF`；pin rename 可替换已有 pin（目标目录 `IsDirectory`），目录 rename 可替换空目录（非空 `NotEmpty`、目标 pin `NotADirectory`、移入自身子树 `InvalidArgument`），后代路径迁移且元数据保留，根路径 `Busy`。③ 权限：`check_access` 经 SGEG `authorize::decide` + `ObjectLabel { owner, sensitivity:0, acl:None }` 与 `FS_CAP_READ`/`FS_CAP_WRITE` 判定；`BPF_OBJ_GET` 先 `fs_bpf_authorize` 再取回对象，缺失路径由 `fs_bpf_get` 返回 `FileNotFound`。④ 对象文件 flags：`BPF_OBJ_GET` 仅接受 `0`/`BPF_F_RDONLY`/`BPF_F_WRONLY`（同时置位或未知位 `EINVAL`）；只读 map fd lookup 允许、update/delete `EPERM`，只写 map fd lookup `EPERM`、update/delete 允许，默认 fd 均允许，info 查询可用；`BPF_OBJ_PIN` 仅接受 `file_flags=0`（任何非零 `EINVAL`，`BPF_F_PATH_FD` 未实现）。⑤ fail-closed 与兼容：所有未实现/非法操作显式错误；BPF-9 每挂载隔离、配额、BPF-8 权限/错误码与锁类 `BPFFS_STATE.bpffs_state`（层级 11）保持不变；`BPF_F_PATH_FD`/通用可写/链接/xattr 等完整 Linux bpffs 扩展登记 B-26。
  - 方案：实现见 `src/kernel/functions/fs/vfs_types.rs`、`src/kernel/functions/fs/bpffs.rs`、`src/kernel/functions/debug/ebpf.rs`、`src/kernel/privileged/debug/ebpf.rs`；回归锁见 `host-tests/tests/bpf_obj_pin_get_test.rs`（9 例）、`host-tests/tests/bpf_bpffs_isolation_test.rs`（2 例）；QEMU 探针 `src/user/init-test/src/bpf_probe.rs` 追加 BPF-10 断言；B-25 关闭，B-26 登记新增边界；详细编排与契约见 [bpf-boundary-closure-project.md](./bpf-boundary-closure-project.md)。
  - 状态：[X]

- **DECISION-BPF-11：socket 接收过滤完整化（inet recvmsg 分散 iov + UDS attach/SCM_RIGHTS）契约**
  - 描述：① inet `recvmsg`/`recvmmsg`：挂 `SocketFilter` 时多段非零 iov 合成逻辑连续缓冲，容量上限 `min(iov 总容量, 4096)`，零长度 iov 跳过；filter 输入为本次接收到的连续前缀 `n`；verdict 0 丢弃并继续下一报文/EOF/EAGAIN，verdict >0 取 `min(verdict, n)` 截断并按 iov 顺序 copy-out，截断尾部不重投；`recvmmsg` 逐 entry 复用并回写 `msg_len`；不回写 `msg_name`/`msg_flags`、不伪报 `MSG_TRUNC`（沿用既有 `sm_recvmsg` 行为），过滤截断按过滤后报文长度返回；过滤器运行错误 fail-closed 返回对应 `Errno`。② UDS 挂载模型：`SO_ATTACH_BPF`/`SO_DETACH_BPF` 支持 UDS；attach 需 `SYSTEM_CAP_BPF`、4 字节 prog fd、`SocketFilter` 类型，重挂替换、detach 幂等；过滤器按 UDS 槽位持有（`dup` 共享、`accept` 不继承、槽位回收释放），接收调用开始快照、在 `UDS_STATE` 锁外执行，运行失败 `EINVAL` fail-closed。③ DGRAM：每报一次过滤（载荷不含 `SO_PASSCRED` 12 字节凭据）；verdict 0 丢弃数据报并释放其 `SCM_RIGHTS`（不安装 fd），继续下一报或 `EAGAIN`；verdict >0 截断载荷但随报凭据与 `SCM_RIGHTS` 随接受结果交付。④ STREAM：每次出队一段过滤；verdict 0 消费丢弃整段并释放该段 `SCM_RIGHTS` 后继续读取下一段；verdict >0 交付 `min(verdict, n)` 但整段被消费（尾部不重投），该消费区间 `SCM_RIGHTS` 随接受结果交付；过滤器先于控制消息安装，无控制缓冲通道仍丢弃并释放句柄。⑤ 锁序与边界：不新增锁类，过滤器槽由既有 `UDS_STATE` 保护、BPF 执行在锁外；BPF-8/9/10 的权限/隔离/bpffs 语义与 `SocketFile` 既有 inet 过滤路径保持不变；B-18/B-19 关闭，其余 B-20..B-24/B-26 继续挂账。
  - 方案：实现见 `src/kernel/functions/net/syscall.rs`（`recvmsg_filtered`）、`src/kernel/functions/net/unix.rs`（UDS 过滤槽与接收策略过滤循环）；回归锁见 `bpf_uapi_abi_test.rs`（20 例）、`bpf_verifier_types_shape_test.rs`（8 例）、QEMU 探针 `bpf_probe.rs` 与 `qemu_bpf_probe_test.sh`；详细契约见 [bpf-boundary-closure-project.md](./bpf-boundary-closure-project.md)。
  - 状态：[X]

### 验收门槛

- **每批收口**
  - 描述：每批必须通过仓库 §2.3 七门槛：`./ci/build.sh all`、`bash ci/audit.sh full`、`make test-host`、`make test-kernel-host`、`make -f Makefile.ci ci-rustdoc`，涉及启动/用户态路径时跑 QEMU 双架构腿；BPF 相关内核/宿主单测按批次新增。
  - 方案：禁止用延时、跳过测试或 `#[allow]`/`#[expect]` 抑制掩盖失败；每次关闭台账条目须同时给出代码、测试与文档契约三面证据。
  - 状态：[]

### 关联

- 缺口台账：[unimplemented-unwired-register.md](./unimplemented-unwired-register.md) BPF 节（B-01..B-26；B-18/B-19 已由 BPF-11 关闭，B-20..B-24 为剩余 BPF-6 边界记账，B-25 已由 BPF-9/BPF-10 关闭，B-26 为 BPF-10 登记的 bpffs 完整 Linux 扩展边界）
- BPF 边界收口工程（批次 1–3）：[bpf-boundary-closure-project.md](./bpf-boundary-closure-project.md)
- 活跃任务总览：[progress-active-tasks.md](./progress-active-tasks.md)
- K-3 验证器类型追踪历史：[decision-d-kview-retirement.md](./decision-d-kview-retirement.md)
- 验证器：[src/kernel/functions/debug/ebpf_verifier.rs](../../src/kernel/functions/debug/ebpf_verifier.rs)
- 运行时/Map/Helper：[src/kernel/privileged/debug/ebpf.rs](../../src/kernel/privileged/debug/ebpf.rs)
- functions 安全代理：[src/kernel/functions/debug/ebpf.rs](../../src/kernel/functions/debug/ebpf.rs)
- 既有宿主形状锁：[bpf_verifier_types_shape_test.rs](../../host-tests/tests/bpf_verifier_types_shape_test.rs)
- BPF UAPI/fd 回归锁：[bpf_uapi_abi_test.rs](../../host-tests/tests/bpf_uapi_abi_test.rs)
- 用户态 BPF 探针：[bpf_probe.rs](../../src/user/init-test/src/bpf_probe.rs)
- BPF 双架构 QEMU 门禁：[qemu_bpf_probe_test.sh](../../scripts/qemu_bpf_probe_test.sh)
- BPF-8 宿主回归锁：[bpf_obj_pin_get_test.rs](../../host-tests/tests/bpf_obj_pin_get_test.rs)
- BPF-9/BPF-10 宿主隔离与文件视图回归锁：[bpf_bpffs_isolation_test.rs](../../host-tests/tests/bpf_bpffs_isolation_test.rs)、[bpf_obj_pin_get_test.rs](../../host-tests/tests/bpf_obj_pin_get_test.rs)
- BPF-11 socket 过滤回归锁：[bpf_uapi_abi_test.rs](../../host-tests/tests/bpf_uapi_abi_test.rs)、[bpf_verifier_types_shape_test.rs](../../host-tests/tests/bpf_verifier_types_shape_test.rs)
- ABI 单源：[src/rust/edgine-abi/src/bpf.rs](../../src/rust/edgine-abi/src/bpf.rs)
