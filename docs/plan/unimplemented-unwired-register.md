# 未实现与未接线记录册

> 这是跨子系统的统一登记册，不是 BPF 单册。每个子系统一个 `##` 节，条目编号用 `<子系统前缀>-NN`；`[]` = 未关闭，关闭必须同时给出代码、测试和文档契约三面证据。
>
> 当前已登记：**BPF**（B-01..B-26）、**MM**（MM-01、MM-02）。后续其他子系统的记录直接在本册末尾追加新节，不再另开单册。
>
> BPF 当前已完成 BPF-1 的 Linux `bpf(2)` UAPI 对齐与对象模型、BPF-2 的权限门与资源配额、BPF-3 的验证器完整化、BPF-4 的运行时预算与解释器基础、BPF-5 的 Map 语义完整化：命令/枚举/attr/helper 编号进入 `edgine-abi::bpf` 单源，map/prog 对象持有真实进程 fd（`close`/`dup`/跨进程隔离），支持 Hash/Array map 与 `BPF_MAP_CREATE/LOOKUP/UPDATE/DELETE`、`BPF_PROG_LOAD`、`BPF_OBJ_GET_INFO_BY_FD` 最小命令子集；`bpf_syscall` 需 `SYSTEM_CAP_BPF`（未授权 `EPERM`），map 参数/内存预算与 Array key_width 校验、`ENOMEM` 分配失败传播已闭合；验证器已升级为 CFG 工作队列与保守状态合流（`LD_IMM64` 常量建模、`STX ATOMIC` 显式拒绝、ctx 只读、EXIT R0 标量校验、helper CALL 编码与 R1-R5 scratch 规则）；解释器具备 `BPF_MAX_EXEC_INSNS` 指令预算、SocketFilter 有界 `LD_ABS/IND` 读取（越界返回 0）、`KTIME_GET_NS` 基于系统 uptime 纳秒、`TRACE_PRINTK` 明确为返回 0 的 ftrace 标记；未支持类型/命令/字段 fail-closed；BPF-5 已补齐 PerCpuHash/PerCpuArray 独立槽与全 CPU 缓冲、`BPF_ANY/NOEXIST/EXIST` 条件更新（`EEXIST`/`ENOENT`/`EINVAL`）及 `MapValuePtr` 验证器 provenance/空检查/边界/代际失效与运行时快照 arena 写穿。BPF-8 已补齐 `BPF_OBJ_PIN`/`BPF_OBJ_GET` 与最小 bpffs 子集，并通过 UDS `SCM_RIGHTS` 双架构验证 BPF map fd 跨进程共享、关闭原 fd 后仍可经 bpffs 取回、接收方切换无 `SYSTEM_CAP_BPF` 身份后调用 `EPERM`；B-25 登记 bpffs 边界（BPF-9 关闭每挂载/命名空间隔离，BPF-10 关闭普通文件视图、元数据操作与 `BPF_F_RDONLY/WRONLY` 访问模式，B-25 已关闭；`BPF_F_PATH_FD` 等完整扩展登记为 B-26）。BPF-6 已补齐 `BPF_PROG_TEST_RUN` 与 SocketFilter 经 `SO_ATTACH_BPF/SO_DETACH_BPF` 的挂载/接收过滤闭环；BPF-11 关闭 B-18（inet `recvmsg`/`recvmmsg` 分散 iov 过滤）与 B-19（UDS `SO_ATTACH_BPF`/`SCM_RIGHTS` 过滤先后语义），未实现的目标类型、挂载点、多轮/批量运行与关联 map/helper 仍显式拒绝并登记在 B-20..B-24。BPF-7 已补齐 `BPF_PROG_LOAD` 的 verifier log（`log_level/log_size/log_buf` 解析、失败文案与成功摘要回写、截断+NUL/非法指针/跨级别错误契约）及用户态最小探针与双架构 QEMU 全链验收；B-01..B-14、B-17 关闭，B-15（完整 helper 集）/B-16（JIT）仍为 `[~]` 后置边界。

## BPF

> **0.1 冻结（2026-12-09，R2-2）**：B-01..B-17 在 0.1 统一后置为 `[~]`，0.1 不启用、不宣称 BPF。唤醒条件：出现真实 BPF 用户态需求或安全审计要求时，先按「BPF 关闭顺序」决策 B-01（Linux ABI 对齐或私有 ABI），再逐项评估；在此之前不实装、不删除条目。
>
> **解冻与工程立项**：BPF 子系统完整化已重启并立项，施工编排见 [bpf-completion-project.md](./bpf-completion-project.md)（BPF-0..BPF-8）；用户已拍板 B-01 采用方案 A（Linux `bpf(2)` UAPI 对齐），BPF-0、BPF-1、BPF-2、BPF-3、BPF-4、BPF-5、BPF-6、BPF-7、BPF-8 已收口，B-01/B-02/B-03/B-04/B-05/B-06/B-07/B-08/B-09/B-10/B-11/B-12/B-13/B-14/B-17 关闭，B-15 基础语义与当前唯一受支持 prog type（SocketFilter）的 helper 白名单已收口但仍为 `[~]`（完整 Linux helper 集随对应 prog type 挂载点再扩），B-16（JIT）保持 `[~]`；BPF-6 收口时暴露的显式拒绝边界登记为 B-18..B-24（`[]`），BPF-8 的最小 bpffs 子集与对象 flags 边界登记为 B-25（`[X]`：BPF-9 关闭每挂载/命名空间隔离，BPF-10 关闭普通文件视图、pin 元数据操作与 `BPF_F_RDONLY/WRONLY` 访问模式），BPF-10 同时把 `BPF_F_PATH_FD`/通用可写/链接/xattr 等完整 Linux bpffs 扩展登记为 B-26（`[]`）；BPF-11 关闭 B-18/B-19，其余条目待后续批次逐项处理。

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
| B-18 | `recvmsg`/`recvmmsg` 分散 iov 过滤边界 | 已关闭（BPF-11） | inet 分散 iov 连续缓冲过滤与截断落位已实现 |
| B-19 | UDS `SO_ATTACH_BPF` 与过滤执行边界 | 已关闭（BPF-11） | UDS attach/detach、全接收入口过滤与 SCM_RIGHTS 先后语义已实现 |
| B-20 | `BPF_PROG_TEST_RUN` 多轮/批量运行边界 | 后置/显式拒绝 | `repeat>1`/per-CPU/batch 语义未定义 |
| B-21 | Kprobe/Tracepoint 程序类型与探针框架 | 依赖缺失子系统 | 动态/静态探针基础设施未建 |
| B-22 | `BPF_PROG_ATTACH/DETACH` 真实挂载目标 | 依赖缺失子系统 | cgroup/LSM 钩子未建，不伪造 socket 语义 |
| B-23 | `PROG_ARRAY` map 与 `bpf_tail_call` | 依赖缺失子系统 | 尾调用依赖 prog 引用 map |
| B-24 | `PERF_EVENT_ARRAY`/`RINGBUF` map 与输出 helper | 依赖缺失子系统 | perf/ringbuf 基础设施未建 |
| B-25 | bpffs 对象文件 flags 与普通文件视图边界 | 已关闭（BPF-9 + BPF-10） | 每挂载隔离、普通文件视图、元数据操作与只读/只写访问模式已实现 |
| B-26 | bpffs 完整 Linux 扩展（`BPF_F_PATH_FD`/可写/链接/xattr） | 后置/显式拒绝 | `BPF_OBJ_PIN` 非零 flags `EINVAL`，写/链接/xattr 不支持 |

### 系统调用与 ABI

- **B-01 ABI 常量与 Linux 不一致**
  - 描述：**已关闭（方案 A，BPF-1）**。用户拍板方案 A：对齐 Linux `bpf(2)` UAPI。`edgine-abi::bpf` 单源导出 Linux 命令号 0..15、map 类型 1..6、prog 类型 1..5、helper 编号、`union bpf_attr` 字段偏移与最小 attr 长度、`BpfMapInfo`/`BpfProgInfo` 布局及编译期大小/偏移断言；`BpfMapType`/`BpfProgType` 枚举值与 Linux 对齐，`BpfMapType::is_supported()` 仅 Hash/Array 为真，未支持类型在 `map_create` 返回 `EOPNOTSUPP` 不再静默退化；`BpfProgType::from_u32` 拒绝未支持的 Linux 类型。
  - 方案：已按方案 A 实施；决策记录见 [bpf-completion-project.md](./bpf-completion-project.md) 的 `DECISION-BPF-01`。
  - 状态：[X]
  - 详情：ABI 单源见 [src/rust/edgine-abi/src/bpf.rs](../../src/rust/edgine-abi/src/bpf.rs)；枚举与对象模型见 [src/kernel/privileged/debug/ebpf.rs](../../src/kernel/privileged/debug/ebpf.rs)；attr 解析见 [src/kernel/functions/debug/ebpf.rs](../../src/kernel/functions/debug/ebpf.rs)；回归锁见 [host-tests/tests/bpf_uapi_abi_test.rs](../../host-tests/tests/bpf_uapi_abi_test.rs)。

- **B-02 程序挂载/执行命令未接线**
  - 描述：**已关闭（BPF-6）**。`BPF_PROG_TEST_RUN` 已接入 `bpf_syscall`，真实调用 `BpfSubsystem::prog_run` 执行已加载 SocketFilter 并回写 `retval`/`duration`/`data_size_out`/`ctx_size_out`；`BPF_PROG_TEST_RUN` attr 最小 64 字节、输入报文上限 65535、`repeat` 仅 0/1、可选 ctx 恰 68 字节并强制回写 `__sk_buff.len`，输出容量不足 `ENOSPC`，关闭 prog fd 后 `EBADF`。SocketFilter 挂载按 Linux ABI 走 `setsockopt(SO_ATTACH_BPF/SO_DETACH_BPF)`（受 `SYSTEM_CAP_BPF` 权限门与 prog type 校验）；`BPF_PROG_ATTACH`/`BPF_PROG_DETACH` 面向 cgroup/LSM 等未实现挂载目标，继续显式 `EOPNOTSUPP`，不伪造 socket 语义。
  - 方案：实现见 `src/kernel/functions/debug/ebpf.rs` 的 `bpf_cmd_prog_test_run`、`src/kernel/functions/net/syscall.rs` 的 `setsockopt_bpf_filter`/`recvfrom_filtered`、`src/kernel/functions/net/socket_file.rs` 的 `attach_bpf`/`detach_bpf`/`apply_bpf_filter`；决策记录见 [bpf-completion-project.md](./bpf-completion-project.md) 的 `DECISION-BPF-06`。
  - 状态：[X]
  - 详情：回归锁见 `host-tests/tests/bpf_uapi_abi_test.rs` 的 `bpf_prog_test_run_executes_and_reports_contracts`/`bpf_prog_test_run_pins_maps_after_fd_close`/`socket_file_attaches_filters_and_filters_packets` 与 `bpf_verifier_types_shape_test.rs` 的 `bpf6_prog_type_ctx_helper_and_socket_mount_contracts`；`BPF_OBJ_PIN`/`BPF_OBJ_GET`/跨进程 fd passing 已由 BPF-8 收口。

- **B-03 程序类型到挂载点未实现**
  - 描述：**已关闭（BPF-6）**。首期只开放 `BPF_PROG_TYPE_SOCKET_FILTER`：加载入口与验证器对 Kprobe/Tracepoint 等无真实挂载消费者的类型显式 `EOPNOTSUPP`；SocketFilter 上下文改为最小 `struct __sk_buff.len` 布局（偏移 0、宽度 4），不再使用 ±4096 盲窗口；SocketFilter 通过 `setsockopt(SO_ATTACH_BPF/SO_DETACH_BPF)` 挂载到 inet socket，并在 `SocketFile::read_at` 与 inet `recvfrom` 接收路径执行（verdict 0 丢弃、正数按原长度截断、运行错误 fail-closed `EINVAL`）；已挂过滤器的 inet `recvmsg` 显式 `EOPNOTSUPP` 防止绕过过滤。
  - 方案：实现见 `src/kernel/functions/debug/ebpf_verifier.rs` 的 `prog_type_supported`/`ctx_access_ok`/`is_valid_helper_for_prog`、`src/kernel/functions/net/syscall.rs` 的 `setsockopt_bpf_filter`/`recvfrom_filtered`、`src/kernel/functions/net/socket_file.rs` 的过滤器槽；新增 `SOCKET_FILE.socket_bpf_filter` 锁类（层级 14）并同步锁序表；决策记录见 `DECISION-BPF-06`。
  - 状态：[X]
  - 详情：Kprobe/Tracepoint 的 `pt_regs`/tracepoint 数据布局与挂载注册未实现，按 fail-closed 保持 `EOPNOTSUPP`；`recvmsg` 分散 iov 过滤与 `BPF_PROG_ATTACH` 挂载目标登记为后续边界。回归锁见 `bpf_uapi_abi_test.rs` 与 `bpf_verifier_types_shape_test.rs`。

- **B-04 BPF FD 生命周期/所有权未接线**
  - 描述：**已关闭（方案 A，BPF-1）**。`BpfSubsystem` 已移除全局 `maps`/`progs` 与 `next_map_fd`/`next_prog_fd`，`map_create`/`prog_load` 返回 `Arc` 对象；functions 层以 `BpfMapFile`/`BpfProgFile` 经 `OpenFile` 安装到当前进程 fd 表，`close(2)` 释放对象引用，`dup` 共享同一对象，跨进程 fd 不可解析，失败路径回滚 `OpenFile` 槽位；对象带全局唯一 id/name/license 元数据并支持 `BPF_OBJ_GET_INFO_BY_FD`。`BPF_OBJ_GET`/`BPF_OBJ_PIN` 与跨进程 fd passing 已由 BPF-8 补齐，不属 fd 生命周期/隔离缺口。
  - 方案：接入进程 fd 表并补 `close`/引用计数/失败回滚/跨进程隔离测试；回归锁见 [host-tests/tests/bpf_uapi_abi_test.rs](../../host-tests/tests/bpf_uapi_abi_test.rs) 的 map/prog fd 生命周期、`dup`/`close`、跨进程隔离与 info 截断用例。
  - 状态：[X]
  - 详情：fd 安装/查找见 [src/kernel/functions/debug/ebpf.rs](../../src/kernel/functions/debug/ebpf.rs) 的 `install_bpf_file`/`lookup_bpf_map`/`lookup_bpf_prog`；对象模型见 [src/kernel/privileged/debug/ebpf.rs](../../src/kernel/privileged/debug/ebpf.rs)。

- **B-05 `sys_bpf` 权限门未接线**
  - 描述：**已关闭（BPF-2）**。新增 SYSTEM 域专用能力位 `SYSTEM_CAP_BPF`（bit11），`functions::debug::ebpf::bpf_syscall` 在初始化检查后、命令解析前调用 `current_has_bpf_capability()`；无此位统一返回 `EPERM`，bootstrap PWM 0 恒有。BPF 对象访问仍以当前进程 fd 表为准（跨进程 fd 不可解析，显式传递由 BPF-8 的 `SCM_RIGHTS` 路径承接），不依赖 UID/root 或 `CAP_SYS_ADMIN` 越权复用。
  - 方案：已按专用能力位落地；回归锁 `bpf_uapi_abi_test.rs::bpf_syscall_requires_system_bpf_capability` 覆盖无能力 `EPERM`（权限门先于命令解析）、授予 `SYSTEM_CAP_BPF` 后放行、登出回 bootstrap PWM 0 放行，以及既有跨进程 fd 隔离用例。
  - 状态：[X]
  - 详情：能力定义见 [src/kernel/privileged/sgeg/capability.rs](../../src/kernel/privileged/sgeg/capability.rs) 与 `sgeg/mod.rs` re-export；入口门见 [src/kernel/functions/debug/ebpf.rs](../../src/kernel/functions/debug/ebpf.rs) 的 `current_has_bpf_capability`/`bpf_syscall`；决策记录 `DECISION-BPF-02`。

### Map 语义

- **B-06 Per-CPU map 类型退化为共享 map**
  - 描述：**已关闭（BPF-5）**。`BpfMapData` 新增独立 `PerCpuHash(BTreeMap<Vec<u8>, Vec<Vec<u8>>>)` 与 `PerCpuArray(Vec<Option<Vec<Vec<u8>>>>)` 存储，不再把 `PerCpuHash`/`PerCpuArray` 并入共享 Hash/Array；`lookup_current_cpu`/`update_current_cpu` 按 CPU 索引读写独立槽，用户态 `MAP_LOOKUP_ELEM`/`MAP_UPDATE_ELEM` 经 `lookup_all_cpus`/`update_all_cpus` 按 `round_up(value_size, 8) * map_cpu_count()` 缓冲区处理全部 CPU（空洞补 0），`map_cpu_count = smp::get_cpu_count().max(1)`；配额估算与 BPF-2 复用，`ProgArray`/`PerfEventArray` 继续显式 `EOPNOTSUPP`。
  - 方案：已按 Linux ABI 每 CPU 独立 value 实现；测试覆盖双 CPU 同 key 独立槽、stride 填充与全 CPU 往返（priv 单测 14 例中的 Per-CPU 用例 + `bpf_uapi_abi_test.rs::map_percpu_and_update_flags_contracts`）。
  - 状态：[X]
  - 详情：实现见 [src/kernel/privileged/debug/ebpf.rs](../../src/kernel/privileged/debug/ebpf.rs) 的 `BpfMapData`/`lookup_current_cpu`/`update_current_cpu`/`lookup_all_cpus`/`update_all_cpus`/`percpu_value_stride`/`percpu_user_buffer_size`；syscall 层见 [src/kernel/functions/debug/ebpf.rs](../../src/kernel/functions/debug/ebpf.rs)；决策记录 `DECISION-BPF-05`。

- **B-07 map update flags 被忽略**
  - 描述：**已关闭（BPF-5）**。函数层解析 attr 偏移 24 的 `flags` 并透传到 privileged 侧，`validate_update_flags` 仅接受 `BPF_ANY(0)`/`BPF_NOEXIST(1)`/`BPF_EXIST(2)`（其他返回 `-EINVAL`）；`check_update_flags` 对已存在 + NOEXIST 返回 `-EEXIST`、不存在 + EXIST 返回 `-ENOENT`；Hash/Array/Per-CPU 路径统一在锁内先判存在性再更新，`update` helper 同样读取并校验 R4 flags。
  - 方案：已按 Linux `bpf(2)` 条件更新语义落地；测试覆盖三种 flags 成功路径、NOEXIST 冲突 `-EEXIST`、EXIST 缺失 `-ENOENT`、非法 flags `-EINVAL` 与非法 flags 不改变 map 代际（`bpf_uapi_abi_test.rs::map_percpu_and_update_flags_contracts` + priv 单测）。
  - 状态：[X]
  - 详情：实现见 [src/kernel/privileged/debug/ebpf.rs](../../src/kernel/privileged/debug/ebpf.rs) 的 `validate_update_flags`/`check_update_flags`/`update_current_cpu`/`update_all_cpus` 与 [src/kernel/functions/debug/ebpf.rs](../../src/kernel/functions/debug/ebpf.rs) 的 `bpf_cmd_map_update_elem`；决策记录 `DECISION-BPF-05`。

- **B-08 MapValuePtr / lookup 指针语义缺失**
  - 描述：**已关闭（BPF-5）**。验证器 `RegType` 新增 `MapValuePtr`/`MapValuePtrOrNull`，`RegState` 携带 `map_id`；`BPF_PROG_LOAD` 经 `current_bpf_map_metas()` 收集当前进程 fd 表中的 map 元数据并由 `prog_load_with_maps` 传入验证器。map helper 要求 R1 为常量 map fd 且元数据存在，`MAP_LOOKUP_ELEM` 返回 `MapValuePtrOrNull`；未做 64 位 `JEQ/JNE imm=0` 空检查前禁止 LDX/STX 或作为 helper 指针；LDX/STX、指针算术与 helper 指针参数按目标 map `value_size` 校验边界；同 map 的 update/delete/lookup 使旧 `MapValuePtr` 失效；MapValuePtr 不可与 Scalar/StackPtr/CtxPtr 互冒充。运行时 `BpfMapValueArena` 以最多 `BPF_MAX_MAP_VALUE_SNAPSHOTS = 16` 个快照承载 lookup 结果（同 map 新 lookup 释放旧快照），LDX/STX 只在 arena 中按完整覆盖区间读写、从不裸解引用寄存器地址；STX 写穿经 `commit_value_at_generation` 校验 map 代际，过期返回 `InvalidMapValue`/`-EAGAIN`。
  - 方案：已按 Linux ABI 的验证器 provenance + 运行时快照双层实现；测试覆盖 lookup→空检查→LDX/STX 正例、未空检查拒绝、越界拒绝、旧指针失效拒绝、MapValuePtr 冒充/非法 helper 指针拒绝、arena 写穿与代际失效（`bpf_uapi_abi_test.rs::prog_load_map_value_ptr_contracts`、verifier 57 例与 priv 14 例）。
  - 状态：[X]
  - 详情：实现见 [src/kernel/functions/debug/ebpf_verifier.rs](../../src/kernel/functions/debug/ebpf_verifier.rs) 的 `RegType`/`verify_with_maps`/`refine_branch_state`/`verify_map_pointer_arg`/`invalidate_map_value_regs` 与 [src/kernel/privileged/debug/ebpf.rs](../../src/kernel/privileged/debug/ebpf.rs) 的 `BpfMapValueArena`/`BpfHelper::execute`/解释器 LDX/STX；syscall 层见 [src/kernel/functions/debug/ebpf.rs](../../src/kernel/functions/debug/ebpf.rs)；决策记录 `DECISION-BPF-05`。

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
  - 描述：**基础语义已收口（BPF-4），当前受支持 prog type 的 helper 白名单已按类型收口（BPF-6），完整 Linux helper 集保持 `[~]`**。现有 helper 中 `KTIME_GET_NS` 使用系统 uptime 纳秒；`TRACE_PRINTK` 为 ftrace marker（校验格式串指针/长度上限，记录 `(fmt_len, arg1)` 并返回 0）；`bpf_get_current_pid_tgid` 已按 Linux 布局实现并返回 `(tgid << 32) | (pid & 0xffff_ffff)`；未知 helper 返回 `-EINVAL`。helper 调用后 R1..R5 scratch 在验证器与解释器均失效/清零；`CALL` 仅接受 dst=0/src=0/off=0 的 helper 编码，BPF-to-BPF 伪调用显式拒绝。验证器新增按 prog type 的 `is_valid_helper_for_prog` 白名单：SocketFilter 仅允许 map lookup/update/delete、ktime、smp processor、trace_printk 与 pid_tgid，其他类型未开放；回归锁见 `bpf_uapi_abi_test.rs`。仍缺 `bpf_get_current_comm`、`bpf_probe_read*`、`bpf_ringbuf_output`、`bpf_perf_event_output`、`bpf_tail_call` 等完整 Linux helper 集：`bpf_get_current_comm` 可从任务元数据独立补齐；`bpf_probe_read*` 随 B-21（探针/追踪上下文与安全缺页读取）；`bpf_tail_call` 随 B-23（`PROG_ARRAY`）；`bpf_perf_event_output`/`bpf_ringbuf_output` 随 B-24（perf/ringbuf map 与基础设施）；其余随对应 prog type 挂载点落地再补，未开放 helper 继续由验证器按类型白名单拒绝。
  - 方案：BPF-6 已建立按类型白名单并把 `bpf_get_current_pid_tgid` 接入 helper 表与执行器；后续新增 prog type 时先定义 ctx/helper 最小集合，再开放加载；未支持 helper 继续 fail-closed。
  - 状态：[~]
  - 触发条件：Kprobe/Tracepoint 等新 prog type 挂载点实现或真实用户态程序需要额外 helper 时按类型补齐。
  - 详情：实现见 [src/kernel/privileged/debug/ebpf.rs](../../src/kernel/privileged/debug/ebpf.rs) 的 `BpfHelper::execute`/`exec_jmp` 与 [src/kernel/functions/debug/ebpf_verifier.rs](../../src/kernel/functions/debug/ebpf_verifier.rs) 的 `verify_helper_call`/`is_valid_helper_for_prog`；决策记录 `DECISION-BPF-04`、`DECISION-BPF-06`。

### 低优先级/可观测性

- **B-16 JIT 未实现**
  - 描述：**未实现（优化）**。模块文档明确“当前仅解释执行，JIT 编译后续实现”；`BpfInterpreter` 是唯一执行引擎。不是安全缺口，但性能与 Linux 差距大。
  - 方案：保持解释器为正确性基线；JIT 另立项，不阻塞 B-10/B-11 的验证器与预算；JIT 前先锁定位/边界契约，避免 JIT 绕过 verifier。
  - 状态：[~]
  - 触发条件：当出现真实 BPF 用户态需求或安全审计要求时，先按「BPF 关闭顺序」决策 B-01（Linux ABI 对齐或私有 ABI），再评估本项；0.1 不实装、不宣称。
  - 详情：模块头注释第 3 条；全仓无 JIT 符号。

- **B-17 `BPF_PROG_LOAD` attr/日志未接线**
  - 描述：**已关闭（BPF-7）**。`BPF_PROG_LOAD` 已解析 `name`/`license`/`log_level`/`log_size`/`log_buf`：`log_level==0` 时日志字段必须为 0，仅支持 `BPF_LOG_LEVEL1`，未实现的 `BPF_LOG_LEVEL2/STATS/FIXED` 及组合返回 `EOPNOTSUPP`，未知位/矛盾组合/level1 缺缓冲 `EINVAL`；验证失败通过 `BpfLoadError.verifier_log` 把拒绝文案写入用户缓冲并保留原 errno，验证成功回写 `verified: insns=N
` 摘要；日志按 `log_size-1` 截断并追加 NUL，写入统一走 `bpf_copy_out` 用户指针校验路径（非法指针 `EFAULT`，写失败不安装 fd）。
  - 方案：实现见 `src/kernel/functions/debug/ebpf.rs` 的 `parse_prog_load_log`/`write_prog_load_log`/`prog_load_success_log`、`src/kernel/privileged/debug/ebpf.rs` 的 `BpfLoadError`、`src/rust/edgine-abi/src/bpf.rs` 的 `BPF_LOG_*` 常量；决策记录见 [bpf-completion-project.md](./bpf-completion-project.md) 的 `DECISION-BPF-07`。
  - 状态：[X]
  - 详情：宿主回归锁 `host-tests/tests/bpf_uapi_abi_test.rs`（`prog_load_writes_verifier_log_on_failure_and_success`、`prog_load_log_request_fail_closed_contracts`，共 19 例）与 `bpf_verifier_types_shape_test.rs::bpf7_verifier_log_contracts`（8 例）；用户态探针 `src/user/init-test/src/bpf_probe.rs`（`[BPF] PASS: create_load_execute_close_chain`）经 `scripts/qemu_bpf_probe_test.sh` 双架构验收，并接入 `ci/audit.sh` full 档。

### BPF-6 边界记账（B-18..B-24）

> 以下条目源自 BPF-6 收口时保留的**显式拒绝边界**；其中 B-18/B-19 已由 BPF-11 关闭，其余仍按 fail-closed 处理，不得把未实现语义伪装成成功。分类记账：B-20 为 BPF 子系统内可继续补的暂缓项；B-21..B-24 依赖尚未建设的内核子系统（探针框架、cgroup/LSM 钩子、perf/ringbuf）。这些条目**不阻塞** BPF-7/BPF-8/BPF-9/BPF-10/BPF-11，均已收口。

- **B-18 `recvmsg`/`recvmmsg` 分散 iov 过滤边界**
  - 描述：**已关闭（BPF-11）**。inet socket 挂载 `SocketFilter` 后，`recvmsg`/`recvmmsg` 不再 `EOPNOTSUPP`；`recvmsg_filtered` 将多段非零 iov 按顺序视为连续逻辑缓冲，容量上限 `min(iov 总容量, 4096)`，过滤器输入为本次读出的连续报文前缀；verdict 0 丢弃并继续接收，正数按 `min(verdict, n)` 截断并依 iov 顺序 copy-out；零长度 iov 跳过；不回写 `msg_name`/`msg_flags`（不伪报 `MSG_TRUNC`）；`recvmmsg` 逐 entry 复用同一路径并回写 `msg_len`。
  - 方案：实现 `recvmsg_filtered` 并替换原 fail-closed 拒绝分支；宿主源码契约锁断言 `recvmsg_filtered`，QEMU 双架构探针以零长度 iov 多段 `recvmsg` 验证截断落位。
  - 状态：[X]
  - 触发条件：已完成。
  - 详情：实现见 `src/kernel/functions/net/syscall.rs::recvmsg_filtered`；契约见 `DECISION-BPF-11` ①；回归锁见 `host-tests/tests/bpf_verifier_types_shape_test.rs` 与 `src/user/init-test/src/bpf_probe.rs::recvmsg_two_iov_expect_ab`。

- **B-19 UDS `SO_ATTACH_BPF` 与过滤执行边界**
  - 描述：**已关闭（BPF-11）**。UDS `setsockopt(SO_ATTACH_BPF/SO_DETACH_BPF)` 已支持：`SO_ATTACH_BPF` 校验 `SYSTEM_CAP_BPF`、4 字节 prog fd 与 `SocketFilter` 类型，过滤器按 UDS 槽位持有（`dup` 共享、`accept` 不继承、重挂替换、detach 幂等）；过滤器在 `UDS_STATE` 锁外执行并在接收调用开始快照。dgram 每报过滤，verdict 0 丢弃并释放随报 `SCM_RIGHTS`，正数截断数据但随报凭据与 `SCM_RIGHTS` 随接受结果交付；stream 每次出队段过滤，verdict 0 丢弃整段并释放该段 `SCM_RIGHTS`，正数截断交付且整段消费（过滤尾部不重投）；过滤器先于控制消息安装，丢弃不泄露 fd，运行失败 `EINVAL` fail-closed。
  - 方案：在 `functions/net/unix.rs` 增加过滤器槽与 `uds_attach_bpf`/`uds_detach_bpf`，重构 stream/dgram 接收策略为「锁内单次出队 + 锁外过滤循环」，由全部 UDS 接收入口共享；`setsockopt_bpf_filter` 去掉 UDS 拒绝分支。
  - 状态：[X]
  - 触发条件：已完成。
  - 详情：实现见 `src/kernel/functions/net/unix.rs`（`UnixSocket.filter`、`uds_attach_bpf`、`uds_detach_bpf`、`uds_recv_stream_with_fds`、`uds_recvfrom_with_fds`）与 `src/kernel/functions/net/syscall.rs::setsockopt_bpf_filter`；契约见 `DECISION-BPF-11` ②–④；回归锁见 `host-tests/tests/bpf_uapi_abi_test.rs::uds_socket_filter_applies_to_dgram_stream_and_detach` 与 QEMU 探针 `uds_filter_dgram_probe`/`uds_filter_scm_probe`。

- **B-20 `BPF_PROG_TEST_RUN` 多轮/批量运行边界**
  - 描述：`BPF_PROG_TEST_RUN` 当前 `repeat` 仅接受 0/1（0 等价单次），`repeat>1` 返回 `EOPNOTSUPP`；`flags`/`cpu`/`batch_size` 必须为 0，非零按未支持字段 fail-closed。缺多轮重复执行的 `retval` 归属、`duration` 统计口径、per-CPU/batch 运行上下文与错误语义。
  - 方案：对齐 Linux `BPF_PROG_TEST_RUN` 的 repeat/batch 语义，明确每轮返回值归属、平均/累计耗时统计与 per-CPU 上下文选择，再开放参数并补正负测试；未定义前保持拒绝。
  - 状态：[]
  - 触发条件：需要性能统计多轮执行或 per-CPU 程序测试运行。
  - 详情：参数门见 `src/kernel/functions/debug/ebpf.rs::parse_test_run_input`（`repeat > 1` 返回 `EOPNOTSUPP`）；契约见 `DECISION-BPF-06` ④。

- **B-21 Kprobe/Tracepoint 程序类型与探针框架**
  - 描述：仅 `BPF_PROG_TYPE_SOCKET_FILTER` 可加载；Kprobe/Tracepoint 在加载入口与验证器显式 `EOPNOTSUPP`。不是简单补枚举：Kprobe 需要动态打点/断点异常处理、文本修改与指令缓存同步、`pt_regs` 上下文、注册注销与重入保护；Tracepoint 需要静态埋点与数据布局。当前内核没有探针/追踪基础设施。
  - 方案：作为独立探针/追踪子系统工程先落地点管理与上下文捕获，再按 prog type 定义最小 ctx/helper 集、挂载注册与卸载路径，最后开放加载并补双架构测试；未实现前加载入口与验证器继续 fail-closed。
  - 状态：[]
  - 触发条件：出现 Kprobe/Tracepoint 真实追踪需求，或探针基础设施立项完成。
  - 详情：拒绝点见 `src/kernel/functions/debug/ebpf.rs`（加载入口）与 `src/kernel/functions/debug/ebpf_verifier.rs::prog_type_supported`；`pt_regs`/tracepoint 数据布局与挂载注册尚未实现。

- **B-22 `BPF_PROG_ATTACH`/`BPF_PROG_DETACH` 真实挂载目标**
  - 描述：`BPF_PROG_ATTACH`/`BPF_PROG_DETACH` 当前显式 `EOPNOTSUPP`。Linux 该命令面向 cgroup/LSM 等真实挂载目标；Edgine 尚无 cgroup BPF 执行钩子与 LSM 钩子框架。不能把它自造映射到 socket：Linux socket 挂载 ABI 是 `setsockopt(SO_ATTACH_BPF/SO_DETACH_BPF)`，自造映射会破坏 ABI 对齐。
  - 方案：随 cgroup/LSM 钩子子系统落地选择最小真实目标类型，定义 attach/detach 生命周期、目标引用、权限门与跨进程边界，并补正负测试；在此之前保持 `EOPNOTSUPP`。
  - 状态：[]
  - 触发条件：cgroup BPF 钩子或 LSM 钩子框架落地。
  - 详情：拒绝点见 `src/kernel/functions/debug/ebpf.rs` 的命令分派；契约见 `DECISION-BPF-06` ①。

- **B-23 `PROG_ARRAY` map 与 `bpf_tail_call`**
  - 描述：`BPF_MAP_TYPE_PROG_ARRAY` 创建/操作目前显式 `EOPNOTSUPP`，`bpf_tail_call` 因此无法实现，验证器按 prog type 白名单拒绝该 helper。缺 prog 引用存储（`Arc<BpfProg>` 生命周期与类型校验）、尾调用跳转与递归/调用次数上限语义。
  - 方案：先落地 `PROG_ARRAY` map（程序对象引用存储、更新/查询、类型与权限校验、配额），再实现解释器有界 `tail_call` 并纳入验证器/运行时预算与循环上限；未实现前 map 创建与 helper 调用均拒绝。
  - 状态：[]
  - 触发条件：需要程序链式尾调用，或 `PROG_ARRAY` map 有真实使用场景。
  - 详情：`ProgArray` 拒绝点见 `src/kernel/privileged/debug/ebpf.rs` 的 map 创建/校验路径；B-15 的 `bpf_tail_call` 缺口归此条跟踪。

- **B-24 `PERF_EVENT_ARRAY`/`RINGBUF` map 与输出 helper**
  - 描述：`BPF_MAP_TYPE_PERF_EVENT_ARRAY` 仍显式 `EOPNOTSUPP`，`BPF_MAP_TYPE_RINGBUF` 未支持；因此 `bpf_perf_event_output`、`bpf_ringbuf_output` 等 helper 未开放。缺 perf event 子系统与 ringbuf 缓冲区/空间预留/提交协议，不能仅补 helper 编号。
  - 方案：分别落地 perf event 框架与 ringbuf map（布局、内存预算、并发预留/提交与消费者协议），再实现对应输出 helper 并补回归；未实现前 map 创建与 helper 调用均 fail-closed，B-15 继续按 `[~]` 跟踪。
  - 状态：[]
  - 触发条件：需要程序向用户态输出 perf/ringbuf 事件，或对应基础设施立项完成。
  - 详情：`PerfEventArray` 拒绝点见 `src/kernel/privileged/debug/ebpf.rs` 的 map 创建/校验路径；B-15 的 `bpf_perf_event_output`/`bpf_ringbuf_output` 缺口归此条跟踪。

- **B-25 bpffs 对象文件 flags 与普通文件视图边界**
  - 描述：**已关闭（BPF-9 + BPF-10）**。BPF-9 已把 bpffs 改为每挂载 `BpfFs` 实例（目录表 + pin 表各 256 项上限在实例内），`mount("bpffs")` 创建独立实例；同命名空间多次挂载互不可见，克隆挂载命名空间复制同一 `Arc<dyn FileSystem>` 共享 superblock，子命名空间卸载/重挂隔离，最后引用释放后 pin 表随实例析构回收；`BPF_OBJ_PIN`/`BPF_OBJ_GET` 经路径解析到的挂载实例分派，不再使用全局静态 `BPFFS_STATE`。BPF-10 补齐：① 普通文件视图：目录 `open(RDONLY)` + `readdir`（排序、偏移枚举）、pinned map 文件普通 `open`/`read` 返回有界 `debug_dump` 调试文本（含固定 `WARNING` 头，64 KiB 上限与 `# truncated` 截断，格式非稳定 ABI）、pinned prog 普通 `open` 返回 `EIO`、目录/文件 `write`/`truncate`/`seek(End)`/`open(TRUNC|APPEND)` 显式 fail-closed（无权限 `BadFd`，有权限 `NotSupported`；目录 `IsDirectory`）；② 每节点元数据（默认目录 `0755`/pin `0600`、根属主 0、pin 记录主体属主）与 `rename`/`chmod`/`chown`（保留元数据、目录子树迁移、冲突/自身子树/根错误码；变更要求 `SYSTEM_CAP_BPF`；普通文件访问由 SGEG `FS_CAP_READ/WRITE` 判定）；③ `BPF_OBJ_GET` 支持 `BPF_F_RDONLY`/`BPF_F_WRONLY`（同时置位/未知位 `EINVAL`），只读 map fd 禁止 update/delete、只写 map fd 禁止 lookup，越权返回 `EPERM`；`BPF_OBJ_PIN` 仅接受 `file_flags=0`（非零 `EINVAL`）。旧句柄入口 `fs_close/fs_read/fs_write/fs_readdir/fs_seek` 保持 `NotSupported`，VFS 正常路径走 inode 句柄。
  - 方案：BPF-9 每挂载隔离实现见 `src/kernel/functions/fs/{vfs_types,vfs_manager,vfs_mount,bpffs}.rs` 与 `src/kernel/functions/debug/ebpf.rs::resolve_bpffs_mount`；BPF-10 普通文件视图/元数据/访问模式实现见 `src/kernel/functions/fs/bpffs.rs`、`functions/fs/vfs_types.rs`（`BpfAccessMode`/`fs_bpf_authorize`/`fs_bpf_pin` 属主）、`functions/debug/ebpf.rs`（map fd 访问模式与 flags 解析）、`privileged/debug/ebpf.rs::debug_dump`。决策记录见 [bpf-boundary-closure-project.md](./bpf-boundary-closure-project.md) 的 `DECISION-BPF-09`/`DECISION-BPF-10` 与 [bpf-completion-project.md](./bpf-completion-project.md) 对应决策。
  - 状态：[X]
  - 触发条件：已关闭；后续若需 `BPF_F_PATH_FD` 或通用可写 bpffs 语义，按 B-26 单独立项。
  - 详情：实现与回归锁：`host-tests/tests/bpf_obj_pin_get_test.rs`（9 例，含 BPF-10 文件视图/元数据/访问模式契约）、`host-tests/tests/bpf_bpffs_isolation_test.rs`（2 例）、`src/user/init-test/src/bpf_probe.rs` 双架构 QEMU 断言（`[BPF] PASS: create_load_execute_close_chain` / `[BPF] PASS: obj_pin_get_scm_rights`）。剩余显式边界已另立 B-26，不混回 B-25。

- **B-26 bpffs 完整 Linux 扩展（`BPF_F_PATH_FD`/可写/链接/xattr）**
  - 描述：**已登记显式拒绝（BPF-10 边界记账）**。Linux bpffs 的 `BPF_OBJ_PIN` 支持 `BPF_F_PATH_FD`（以 fd 指向目录并相对于 `pathname` 解析），当前实现仅接受 `file_flags=0`，任何非零 flags 返回 `EINVAL`；bpffs 也不是通用可写/完整链接文件系统：不支持硬链接、符号链接、设备节点、xattr，普通文件 `write`/`truncate`/`open(TRUNC|APPEND)` 与旧句柄入口显式 `NotSupported`/`BadFd`，pin 文件只提供只读调试文本视图，不提供可写 map 语义。
  - 方案：BPF-10 在 `functions/debug/ebpf.rs::validate_obj_pin_flags` 与 `functions/fs/bpffs.rs` 头部契约中保持上述路径 fail-closed，不伪装为支持；若后续真实工具链需要 dirfd 相对 pin 或完整 bpffs 语义，先定义 `BPF_F_PATH_FD` fd 校验/挂载路径解析及可写/链接/xattr 契约与回归，再按独立工程打开对应能力。当前不阻塞 BPF-10/B-25 收口。
  - 状态：[]
  - 触发条件：出现经 `BPF_F_PATH_FD` 相对目录 pin 的真实需求，或需要 bpffs 可写/链接/xattr 完整 Linux 语义。
  - 详情：拒绝点与边界说明见 `src/kernel/functions/debug/ebpf.rs::validate_obj_pin_flags`、`src/kernel/functions/fs/bpffs.rs` 的 `open_access`/`BpfPinInode`/`FileSystem` 实现及 [bpf-boundary-closure-project.md](./bpf-boundary-closure-project.md) 的 BPF-10 非目标。

### BPF 关闭顺序

- **先决策 B-01**：ABI 对齐还是私有 ABI，决定后面是否值得补命令面；未决策前不扩 B-02/B-17。
- **再补安全边界**：B-05 权限门、B-04 所有权/生命周期、B-10 路径敏感、B-11 指令预算。四项都比“多支持几个 helper”优先。
- **再补 map 语义**：B-06 Per-CPU、B-07 flags、B-08 `MapValuePtr`、B-09 配额。B-08 仍按旧册口径：当前保持 status-only，出现真实指针语义需求再按 A 方案立项。
- **最后补执行闭环**：B-02/B-03 挂载与 `PROG_TEST_RUN` → B-13 包读取 → B-14 原子 → B-15 helper 集 → B-17 verifier log（已收口）→ B-16 JIT 另立项。

### BPF 关联

- BPF 完整化计划：[bpf-completion-project.md](./bpf-completion-project.md)（BPF-0..BPF-8 已全部收口；[bpf-boundary-closure-project.md](./bpf-boundary-closure-project.md) 的 BPF-9/BPF-10 已关闭 B-25，BPF-10 留下的完整 Linux bpffs 扩展登记 B-26；B-01 已拍板方案 A）。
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
