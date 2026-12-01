# BPF MapValuePtr 债务

> K-3 把验证器的指针 provenance 收口到 `StackPtr` / `CtxPtr`；`MAP_LOOKUP_ELEM` 仍只返回 0/1 状态码，不返回 map value 指针。本册把该 ABI 缺口单独登记为债务，禁止后续把状态码误当指针，或直接用 `Scalar` 冒充 `MapValuePtr`。

## 债务描述

- **当前 ABI 事实**
  - 描述：`BpfHelper::execute` 的 `MAP_LOOKUP_ELEM` 分配临时 `Vec<u8>`，调用 `BpfMap::lookup` 把 value 复制进去，然后返回 `u64::from(bool)`；临时 value 随即释放。eBPF 程序拿到的只是“命中/未命中”状态，不是可解引用的指针。
  - 方案：维持 status-only 语义；验证器不引入 `MapValuePtr`，helper 返回值按标量处理。未来若引入指针返回值，必须先完成本册的存储/生命周期设计。
  - 状态：[]
  - 详情：`BpfMap` 的存储为 `IrqSpinLock<BTreeMap<Vec<u8>, Vec<u8>>>`（Hash）或 `IrqSpinLock<Vec<Option<Vec<u8>>>>`（Array）。`update` 会替换 `Vec`，`delete` 会释放槽位，value 地址不具备跨 helper 调用的稳定性；直接把 `Vec::as_ptr()` 作为返回值会留下 UAF 窗口。

- **验证器缺口**
  - 描述：K-3 的 `RegType` 只有 `NotInit` / `Scalar` / `StackPtr` / `CtxPtr`；`helper_args` 对 `MAP_LOOKUP_ELEM` 的返回寄存器 R0 只做“置标量”，没有 map value 指针类型、尺寸和失效规则。
  - 方案：债务清偿时新增 `MapValuePtr`（至少携带 `map_id` / `value_size` / 代际或生命周期标记），并让 LDX/STX、helper 参数、指针算术和 helper 调用后的失效规则识别它；禁止复用 `Scalar` 或把任意常量强制转换。
  - 状态：[]
  - 详情：验证器当前无法从 `BpfProg` 直接取得 map fd → `value_size` 映射；`BpfVerifier::verify` 只接收程序，不接收 map 表。若选 Linux 语义，必须扩展 trait 或程序加载路径，把 map 元数据带到验证阶段，并支持 map fd 常量的来源追踪。

- **风险边界**
  - 描述：当前 status-only 路径本身不暴露指针，因此不存在“现有 helper 返回值被解引用”的直接内存破坏；债务是 ABI 不完整和未来扩展误用风险，不是已可利用漏洞。
  - 方案：在 K-3 的 helper 注释与本文档同时保留“不得把状态码当指针”的约束；新增任何返回指针的 helper 必须同批补 `MapValuePtr`、运行时边界和生命周期测试。
  - 状态：[]
  - 详情：`arg_bytes` 只校验 helper 的入参指针落在解释器栈/ctx 内；它不能替代 map value 指针的存储稳定性。若未来把 `arg_bytes` 复用于 map value，仍需独立的 keepalive/代际校验。

## 可选实现路径

- **路径 A：Linux 语义的稳定 map value 指针**
  - 描述：把 map value 改为地址稳定的存储（如带引用计数的 `Arc<[u8]>` 或固定槽 slab），`MAP_LOOKUP_ELEM` 返回 value 指针；解释器在一次运行内持有 keepalive，map update/delete/free 使旧指针失效。
  - 方案：验证器跟踪 map fd 常量并取得 `value_size`，新增 `MapValuePtr { map_id, size, generation }`；LDX/STX 按 size 校验；`MAP_UPDATE/DELETE` 及可能修改 map 的 helper 调用后把相关指针标记失效；运行时对每次访问复核 generation/边界。需要改 `BpfVerifier` 接口或 `prog_load` 元数据通路。
  - 状态：[]
  - 详情：这是与 Linux eBPF 语义最接近的路径，但改动面最大，涉及 `BpfMap` 存储、验证器 trait、helper 返回值规则和程序生命周期；必须新增 update/delete 后旧指针拒绝、map 释放后拒绝、跨 helper 调用 keepalive 等负测试。

- **路径 B：解释器 scratch 的简化 value 指针**
  - 描述：不改变 `BpfMap` 存储；每次 lookup 把 value 复制到解释器持有的固定 scratch 区，返回 scratch 内偏移；指针只在本次 `BpfInterpreter::run` 内有效，下一次 lookup/update/delete 使其失效。
  - 方案：验证器把 `MapValuePtr` 限定在 scratch 窗口（类似 ctx 的静态窗口），运行时 LDX/STX 对 scratch 做真实边界检查；map value 超过 scratch 上限时 lookup 返回失败。文档明确这是 Edgine 简化语义，不承诺 Linux 的“指针随 map 更新反映新值”。
  - 状态：[]
  - 详情：实现比路径 A 小，但需要给解释器增加 scratch 生命周期和每次访问的边界检查；仍要防止把 scratch 指针当栈指针或 ctx 指针。适合只服务内部探针、不追求 Linux 兼容的场景。

- **路径 C：永久保持 status-only**
  - 描述：明确 Edgine BPF 是受限内部 ABI，`MAP_LOOKUP_ELEM` 只报告命中；不引入 `MapValuePtr`，不模拟 Linux 指针语义。
  - 方案：在公开 helper 文档、验证器注释和本册固定该契约；新增形状锁禁止 `MapValuePtr` 或 `from_raw_parts` 形式的 map value 返回值；若未来出现真实 eBPF 程序依赖指针语义，再按路径 A 立项。
  - 状态：[]
  - 详情：这是当前 K-3 的实际选择，代价是与 Linux eBPF 程序不兼容；优点是零新增生命周期面，不会把不稳定的 `Vec` 地址暴露给被加载程序。

## 推荐与退出条件

- **推荐**
  - 描述：当前保持路径 C，把债务登记为“ABI 不完整、无现存可利用面”；只有出现真实 eBPF 程序需要 `bpf_map_lookup_elem` 指针语义时，才按路径 A 立项，路径 B 仅用于内部探针的临时方案。
  - 方案：在 K-3 的 `helper_args` 注释与本册保留同一口径；新 helper 评审必须回答“返回值是否是指针、由谁保证生命周期”。
  - 状态：[]
  - 详情：不把“K-3 已通过”误读为“map value 指针已支持”；K-3 的测试只覆盖 status-only helper 与栈/ctx 指针。

- **债务清偿验收**
  - 描述：选定路径后，必须同时满足类型、生命周期、边界和负测试四类判据，才算关闭本债务。
  - 方案：类型面 = `MapValuePtr` 与 `Scalar`/`StackPtr`/`CtxPtr` 不可互冒充；生命周期面 = update/delete/free/下一次 lookup 的失效规则；边界面 = LDX/STX 与 helper 参数按 `value_size` 校验；负测试面 = 标量冒充、越界、失效后访问、map 释放后访问全部拒绝。
  - 状态：[]
  - 详情：若选路径 C，则验收改为“公开文档 + 形状锁 + 负测试证明不存在 map value 指针生产者”，并保留本册为开放债务而非已清偿。

## 关联

- K-3 条目：[decision-d-kview-retirement.md](./decision-d-kview-retirement.md) 的「K-3：BPF 验证器类型追踪」。
- 验证器实现：[src/kernel/functions/debug/ebpf_verifier.rs](../../src/kernel/functions/debug/ebpf_verifier.rs)。
- 运行时 helper / Map：[src/kernel/privileged/debug/ebpf.rs](../../src/kernel/privileged/debug/ebpf.rs)。
- 形状锁：[host-tests/tests/bpf_verifier_types_shape_test.rs](../../host-tests/tests/bpf_verifier_types_shape_test.rs)。
