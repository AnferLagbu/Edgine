# 工程纪律性规范

> 约束后续新代码的工程规范。已有代码的解耦进度见 docs/plan/archive/engineering-discipline.md。所有开发者（含 AI）提交新代码前必须遵守本文件。

## 这是什么

### 范围与配套

工程纪律性规范的范畴。范围：约束后续新代码的工程规范；配套：docs/plan/archive/engineering-discipline.md（已有代码解耦进度）/ guide-dev.md（架构开发场景）/ explain-framekernel.md（安全不变式 I1-I6）/ AGENTS.md（项目硬约束）；0 铁律 + 13 章节 + 1 提交检查清单 + 1 存量问题处理策略。

## 为什么这样设计

### 0 铁律（零容忍，违反即拒收）

硬规则的**编号、条数与定义只有一个持有者**：[AGENTS.md §5 硬规则（零容忍）](../../AGENTS.md#5-硬规则零容忍违反即拒收)。本文不自持 F 表副本（P-70 甲 单源化）——旧副本停在 F6、缺 F7/F8/F9，并把 `audit_deadlock_matrix.py` 错归进 F6 的审计子集（P-68 消掉的编号二义的第二个副本），按编号检索会得到两套答案。同理，**门禁脚本清单**以 AGENTS §2.2 为准、**验证门槛**以 AGENTS §2.3 为准（本地一键判据 = `bash ci/audit.sh full`，裸命令缺省档是 `quick`，不构成验收依据）。本文只承载编码风格与工程纪律条款（下列 1–13 章节）。违反任一硬规则即拒收 PR，不接受"先合并再修"。

## 如何使用

### 1 禁止耦合

4 条耦合规则：1.1 跨子系统禁止直接访问内部（子系统 A 调用 B 只能通过 B 的 mod.rs re-export 或 api.rs，不得直接访问 B 的内部子模块）；1.2 禁止隐式依赖传递（A 依赖 B，B 依赖 C，A 不得直接使用 C 的类型/函数除非 A 也显式声明依赖 C）；1.3 禁止 functions 层反向依赖（functions A→functions B→privileged→functions A 形成循环时，按 AGENTS §4.2.3 的条件选择 trait 注入、回调接口或同址登记解耦，不做无消费者的空壳 trait）；1.4 禁止跨层传递内部类型（privileged 内部类型如 Process/MmStruct 的裸字段不得作为 functions 公开 API 的参数或返回值，用 PID 或句柄）。

F3 的边模型口径（`audit_coupling.py`，P-65 乙 收口）：依赖边只取**声明级** use 语句 —— 单行与跨行的 `use` 以及 `pub use` 都成边，`//` 行注释与 `/* */` 块注释里的 use 不成边（否则被注释掉的历史导入会造出幽灵环）。非 use 行的**限定调用**（如 `crate::privileged::mm::pmm_get_free_pages()`）不参与**阻断**边模型。P-73 丙 起另建一份**只报告不阻断**的 D 类引用级矩阵：掩掉注释、字符串字面量与 use 语句后，按 `crate::privileged::<mod>` / `crate::functions::<mod>` 限定路径聚合模块对与双向环，读数写进 `other/target/audit/dependency-matrix.json` 的 `reference_level_edges` 字段；该矩阵**不进基线、不影响退出码**（读源失败仍 fail-closed）。它仍含 `#[cfg(test)]` 载体与宏体路径，**别名导入**（`use … as …`）不捕获，故读数只作趋势观察，稳定若干轮后再裁是否进对账。P-74 甲 起，同一判据补上**跨层**面：`check_internal_access` 以 `cross_layer=True` 扫 `functions/` 对内部子模块清单的声明级导入（HIGH ⇒ 阻断），跨层时不再沿用「目标模块 == 所在模块」的同名跳过（两层同名不代表访问合法），存量只保留三条**具名豁免** —— `functions/mm/numa.rs`、`functions/proc/oomd.rs`、`functions/proc/sched_policy.rs` 对 privileged 同名内部模块的 glob re-export 兼容层，新增豁免一律拒收，须先补公开出口或另立裁定；`privileged::syscall::raw` 同时收进 `audit_functions_boundary.py` 的 F2 黑名单，functions 只能走 `privileged::syscall::api` 的 safe 包装（`validate_user_ptr` / `validate_user_buf` / `write_*_to_user` / `read_*_from_user` / `get_ticks` / `read_keyboard_byte`）。禁止环的判据不是阈值而是与机器派生基线 `scripts/audit_coupling.baseline.json` 的双向对账 —— 基线外的新环、任一方向边计数增加、以及环已减弱而快照未同步，三种情形都阻断；快照只能由 `--update-baseline` 从同一份扫描结果重铸，脚本内不保存手写环清单。`privileged` 层的少数底层对（如 `arch↔sync`、`mm↔tests`）列在脚本的允许紧耦合名单里，不进基线；`functions` 层没有该名单，任一环都进对账。

### 2 禁止硬编码

4 条硬编码规则：2.1 跨子系统常量：子系统 A 中使用的、属于子系统 B 的常量，必须在 privileged::config 或 functions::config 中定义，不得在 A 内部硬编码；2.2 魔数：所有数字常量必须有命名，唯一例外 0/1/-1 等上下文明确的字面量；2.3 字符串路径：文件系统路径、设备名等不得在代码中硬编码，通过配置或参数传入；2.4 页大小：页对齐/页大小语义必须引用 `privileged::config::memory::PAGE_SIZE`（或其 `privileged::mm` re-export），不得新写 `4096` / `0x1000`。非页语义的缓冲区容量（如路径长度、环大小）应使用独立命名常量，不在此列。

### 3 禁止耦合性代码

3 条耦合代码规则：3.1 禁止顺手优化：修改现有代码时只改必须改的内容，每一行改动必须能追溯到用户请求或明确的 bug 修复；3.2 禁止过度抽象：不为单次使用的代码创建 trait/抽象，不为将来可能需要预留扩展点，三行重复代码优于一个过早抽象，问自己"一个资深工程师会认为这太复杂了吗？"；3.3 禁止功能膨胀：新功能的实现范围必须严格匹配需求，不得添加需求未提及的辅助功能/灵活性/可配置性/不可能场景的错误处理。

**3.4 SIMPLIFIED 注释标记（简约实现路径专属，AGENTS.md §11.3 联动）**：当代码选择"简约实现"路径（默认），被简化之处必须在代码注释中显式标记，便于审查时识别简化意图与扩展边界。格式：`// SIMPLIFIED: <具体简化点>; <影响面>; <何时需扩展>`。反例：仅写 `// 简化实现` 或 `// TODO 完善` 不合格 — 必须说明"简化了什么 + 影响 + 何时需扩展"。典型触发场景：跳过错误处理路径 / 合并分支 / 硬编码魔法数 / 省略 trait 抽象 / 简化为 if-else 而非 match / 复用其他模块内部接口 / 暂用全局可变替代局部状态。

**3.5 关键例外前置询问（AGENTS.md §11.3 联动）**：当工程涉及架构关键路径（调度器 / 同步原语 / 安全敏感模块 / TCB 边界）或工程复杂度具有二义性（"最小 demo 还是工业级实装"），AI 不得自行选择实现路径，必须先向用户提问，由用户显式授权后再施工。已按 A 方案施工后才发现"应该选 B"，必须登记为预存问题（AGENTS.md §9.2），不擅自追加范围。

### 4 代码质量

4 项代码质量规则：4.1 functions 层 crate 根 #![forbid(unsafe_code)]（编译期硬执法，覆盖块 / fn / impl / trait 四形，局部 allow 不能覆盖）+ 新文件首行 #![deny(unsafe_code)] + //! @SAFE: 本文件不含 unsafe 代码。所有 unsafe 操作已委托至 privileged API；4.2 privileged 层新 unsafe 块必须配 // SAFETY: <前提条件>; <调用方保证>; <硬件契约>（块 / impl 由 clippy undocumented_unsafe_blocks 检测、存量由 audit_safety_debt.py 棘轮拦新增，fn / trait 由 missing_safety_doc 在 -D warnings 下硬执法，unsafe extern / 引用面由 audit_safety_coverage.py 判 100%）；4.3 中文注释强制（audit_comment_language.py 硬阈值 0 violations）；4.4 公共 API 必须有文档注释（存在性由 rustc `missing_docs` 作准 —— 已清零模块写 #![deny(missing_docs)] 由编译门槛硬执法，存量由 audit_missing_docs_debt.py 棘轮拦新增；中文语言面由 audit_public_api_docs.py 判。旧文本写的 clippy missing_docs_in_crate_items 是不存在的 lint 名，据其声称的执法从未生效）。

### 5 中断与原子

4 条中断与原子规则：5.1 中断上下文禁止睡眠操作（持锁期间禁止 schedule/yield/block）；5.2 原子操作 Ordering 正确（Acquire/Release/SeqCst 根据同步需求选择）；5.3 资源获取/释放严格配对（RAII/智能指针/ScopeGuard）；5.4 失败路径 LIFO 反序回滚（分配顺序反向释放）。

### 6 trait 抽象

5 条 trait 抽象规则：6.1 策略注入按条件采用——仅当策略实现可由 sound safe API 表达且机制能廉价校验输出/回调上下文时，机制留 privileged，契约由 privileged 公开导出，实现放 functions；不做空壳 trait，不把只有 privileged 单实现的 trait 当作注入证据，策略不可用时 privileged 内置 fail-closed 回退；同址例外按 AGENTS §4.2.2 登记；6.2 trait dispatch 优先静态分发（impl Trait 优于 Box<dyn Trait>，单态化 0 开销）；6.3 trait 方法配 #[inline] 提示内联（0 开销；`#[inline(always)]` 已被 clippy `inline_always` 全仓清零, P-64 第九批）；6.4 trait 方法 &mut self 而非 &mut dyn（编译期类型已知）；6.5 避免在 poll 路径分配/锁。

### 7 类型与内存

3 条类型与内存规则：7.1 优先使用强类型（新类型模式 NewType/Pid/Handle）；7.2 禁止裸指针出现在 public API（&mut T/&T/智能指针）；7.3 内存分配失败必须显式处理（返回 Result/Option，禁止 unwrap）。

### 8 错误处理

3 条错误处理规则：8.1 统一错误类型（KernelError 跨子系统，禁止传递子系统内部错误类型）；8.2 可恢复错误用 Result（禁止 panic!() 用于业务逻辑）；8.3 非 test 代码不得 unwrap()（**当前无机械执法点**，由 review 把关；`audit_safety_coverage.py` 只判 privileged 的 SAFETY 注释覆盖，不判 unwrap，存量待专项治理）。

### 9 测试

3 条测试规则：9.1 修改跨模块接口必须补充集成测试（host-tests）；9.2 公共 API 必须有单元测试（no_std 单元测试 + host-tests 集成测试）；9.3 性能指标按**绝对预算**判定——`host-tests/tests/perf_metric_test.rs` 以 release 实测对比 `host-tests/benches/baseline.json` 每项的 `budget_ns_per_op`（记录器按 k 次采样中位 × 10 向上取整钉下），重录时机是算法改进 / 依赖或工具链升级（`make -f Makefile.ci ci-bench-record`），不要求每次 PR 更新读数，也不使用相对 15% 判据（宿主抖动会被读成回归，详见 AGENTS.md §8）。

### 10 文档

4 条文档规则：10.1 修改模块接口或依赖关系时，必须同步更新 guide-dev.md 和 audit-*.md（新审计/报告写 docs/report/, 历史文档留在 docs/plan/）；10.2 公共 API 必中文文档注释（执法口径见 4.4）；10.3 plan/ 文档按新规则（标题+章节+条目描述+方案+状态+详情）；10.4 commit message 记录变更。

### 11 多架构

3 条多架构规则：11.1 架构特定代码 cfg 门控（#![cfg(target_arch = "x86_64")]）；11.2 优先使用架构无关代码（portable 类型/接口）；11.3 双架构编译验证（x86_64 + aarch64）。

### 12 提交检查清单

14 项提交前确认。基础（4 项）：双架构编译 0w0e / 核心审计全绿（判据 = `bash ci/audit.sh full`，脚本清单见 AGENTS §2.2）/ host-tests 通过 / 文档同步更新（commit message）；耦合与编码（5 项）：无新增 functions 层 unsafe / 无新增跨子系统内部访问 / 无新增循环依赖 / 无硬编码跨子系统常量 / 无顺手修改无关代码；内核安全（5 项）：中断上下文无 sleep 操作 / 原子操作 Ordering 正确 / 资源获取/释放严格配对 / 失败路径 LIFO 反序回滚 / privileged 修改通过 I1-I6 自检。

### 13 存量问题处理

4 步处理策略：(1) 触及时修复：修改该模块时顺带修复；(2) 标记待修：用 // TODO(TCB): 策略可提取到 functions 标注；(3) 禁止忽视：不允许以"历史遗留"为由永久搁置；(4) 新代码零容忍：新代码必须 100% 符合本规范，不允许"先写再改"。

## 工作原理

### 6 层防护机制

6 层防护。编译期：functions/mod.rs 顶部 #![forbid(unsafe_code)] 强制 functions 0 unsafe；静态检查：审计脚本清单以 AGENTS §2.2 为唯一持有者，本地一键入口 `ci/audit.sh`（本文不复制清单，P-70 甲）；编译验证：双架构 cargo check 0w0e + clippy 0 warning；测试：host-tests + QEMU 集成测试；miri-tests 已删除，UB 检测由 Rust 编译期 + 上述审计腿覆盖；人工审查：PR review 流程覆盖本规范 13 章节；文档同步：plan/ + explain/ 两层文档自动维护。

## 注意事项

### 违反铁律即拒收

AGENTS §5 的硬规则是硬约束，零容忍，违反即拒收 PR，不接受"先合并再修"。编号与条数不在本文重复持有（P-70 甲 单源化，见 §0）。

### 新代码 100% 合规

不允许"先写再改"。存量代码可按 §13 策略渐进修复，新代码必须 100% 符合本规范。

### 跨架构同步

x86_64 + aarch64 双架构必须同时通过。任何架构特定代码必须配 cfg 门控，双架构编译验证。

### 不为将来预留

准则 §0 严格适用。不为"将来可能用"预留扩展点/抽象/配置。

## 交叉引用

### 依赖清单

4 个依赖源：guide-dev.md（架构开发场景指导）/ explain-framekernel.md（安全不变式 I1-I6 定义）/ docs/plan/archive/engineering-discipline.md（已有代码解耦进度）/ AGENTS.md（项目硬约束）。

### 被引用清单

1 个被引用源：commit message 记录变更。