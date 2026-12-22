# AGENTS.md

> **用途**：Edgine 内核工程的 agent 工作合同：东西放哪、怎么跑、怎么判、什么不能做。
>
> **优先级**：用户当前指令 > 本文件 > `docs/` 文档；冲突时先问用户。
>
> **硬规则**：§5 的 F1–F9 零容忍，违反即拒收。
>
> **必读**：开始任何任务前读本文件 + `docs/README.md` + `docs/explain/` 下全部文档。
>
> **文档保护**：`AGENTS.md` 未经用户明确授权禁止改动；需改先请示。
>
> **关联**：`docs/README.md`（文档格式）/ `docs/explain/spec-engineering.md`（编码规范）/ `docs/explain/`（架构与子系统）。

## 1. 仓库布局

| 路径 | 放什么 | 谁决策 / 实施 |
|---|---|---|
| `src/kernel/privileged/` | TCB 子树：允许 unsafe，硬件抽象与机制原语 | 用户决策 / AI 实施 |
| `src/kernel/functions/` | 100% safe Rust：策略与业务 | 用户决策 / AI 实施 |
| `src/kernel/functions/net/smoltcp/` | vendored smoltcp，锁定 | 升级时用户授权 + AI |
| `src/user/`, `src/rust/` | 用户态程序；`edgine-abi` 是 ABI 常量单源 | AI 实施 / 用户审查 |
| `host-tests/` | host 侧单元与集成测试 | AI 实施 / 用户审查 |
| `docs/plan/` | 工程与任务计划 | 用户决策 + AI 撰写 |
| `docs/design/` | 子系统的设计立场：要演化成什么样、为什么 | 用户决策 + AI 撰写 |
| `docs/explain/` | 项目引导、架构与现状解释 | 用户决策 + AI 撰写 |
| `docs/report/` | 一次性结果报告；正文只读 | 用户决策 + AI 撰写 |
| `scripts/`, `ci/`, `tools/` | 工具与 CI 脚本 | AI 实施 / 用户审查 |

> 分工：用户负责方向、边界与授权；AI 负责调研、实施、验证与文档同步。

## 2. 构建与测试

> §2.3 是门槛清单的唯一来源；其他章节只引用，不复制条数。

### 2.1 构建命令

| 场景 | 命令 | 判据 |
|---|---|---|
| 双架构编译 | `./ci/build.sh all` | x86_64 + aarch64 均 0 error / 0 warning |
| 单架构开发 | `./ci/build.sh x86_64` | 0 error / 0 warning |
| host-tests | `make test-host` | 全部通过 |
| 内核单测 | `make test-kernel-host` | 0 failed |
| QEMU | `./scripts/qemu_boot_test.sh x86_64` | 启动与集成判据全过 |

**产物落点**

- 用户态产物落 `other/build/<arch>/user/`；内核 `kernel.bin` / `kernel.flat` / `kernel-aarch64.img` / `kernel.map` / `stage1.bin` / ISO 落 `other/build/<arch>/`，两架构互不覆盖。
- **D4 零嵌入**：内核不再 `include_bytes!` 用户态字节；init / initramfs cpio / wasm 桩由引导器作 boot-module 交付（x86 GRUB `module2`，aarch64 `-initrd` 或 U-Boot `initrd`），内核经 `privileged::boot::initrd_blob()` 取当前有效区。
- **架构硬判据**：`scripts/verify_image_arch.py` 判产物 ELF 头 `e_machine`；内核 `privileged::proc::elf::verify::EXPECTED_E_MACHINE` 只收本编译目标；`src/kernel/build.rs` 的 `cargo:rerun-if-changed` 必须绝对路径。`kernel.flat` 尺寸**不是**架构判据；工具自测 `python3 scripts/tests/verify_image_arch_selftest.py`。

> **pre-push**：hook 强制双架构 `boot_module_build`，只是最低构建线，不替代 §2.3；安装与绕过规则见 §7.3。

### 2.2 核心审计脚本（硬规则门槛）

| 脚本 | 管什么 | 对应规则 / 档位 |
|---|---|---|
| `audit_functions_boundary.py` | functions 边界：privileged 内部模块、裸指针解引用、子模块非白名单依赖 + 顶层 re-export | F2 |
| `audit_safety_coverage.py` | privileged 的 `unsafe extern` / 引用面 SAFETY 100% | F4 |
| `audit_safety_debt.py` | clippy `undocumented_unsafe_blocks` 读数与侧车对账；存量 0，新增即红 | F4 / full |
| `audit_deadlock_matrix.py` | 锁顺序、中断上下文、递归锁 | 附加 |
| `audit_coupling.py` | 跨模块循环依赖（边 = 声明级 `use` / `pub use`，含跨行语句；非 use 行的限定调用不成边，P-73） | F3 |
| `audit_comment_language.py` | 中文注释 | F7 |
| `audit_c_naming.py` | C 类型后缀、kmalloc/kfree 位置；函数名 snake_case 由 rustc 执法 | 附加 |
| `audit_repr_c.py` / `audit_volatile_access.py` / `audit_static_mut.py` | repr(C) 字段错位、volatile 访问、static mut 防线 | 附加 |
| `audit_orphaned_init.py` / `audit_unwired_pub_fn.py` | 孤儿 init、未接线 syscall；R2 阻断，R1 仅报告 | F9 配套 |
| `audit_dead_code_comment.py` | 死代码抑制、构建参数逃逸、clippy/rustc 抑制侧车对账 | F9 |
| `audit_public_api_docs.py` + `audit_missing_docs_debt.py` | 公共 API 中文文档语言面 + `missing_docs` 存在性 | F8 / full |
| `audit_tcb_ratio.py` | TCB 占比统计，软约束 < 64% | 报告 |

- 上表是核心，不是全部；完整清单以 `scripts/` 与 `ci/audit.sh` 为准。
- **full 档额外腿**：单源 = `ci/audit.sh` 的 `AUDIT_REQUIRED_LEGS_FULL`；`scan_obsolete_naming`（废弃命名，阻断）、`audit_safety_content`、`audit_implicit_deps` 等在此档执行；`tools/check_doc_paths.py` 也是 full 阻断腿。
- **F4 分工**：unsafe 块 / impl 由 clippy `undocumented_unsafe_blocks` 执法（默认 allow，四树 clippy 腿与 2b feature 维均显式 `-D`）；pub unsafe fn / unsafe trait 由 `missing_safety_doc`（`-D warnings` 已硬执法）；`unsafe extern` / 引用面由 `audit_safety_coverage.py` 判 100%。
- **F8 射程口径（P-60 甲）**：存在性面取 `src/kernel` 三个 workspace 成员的 rustc `missing_docs`，由 `audit_missing_docs_debt.py` 对账；语言面由 `audit_public_api_docs.py` 只判 `privileged/` 可达公共 API。`host-tests` / `src/user` 不在 F8 射程。
- **定点锁口径**：`audit_repr_c.py` 已转树级发现式——**判据射程 = `pub struct` 且字段含 `UnsafeCell`/`Cell`/`NonNull` 且字段数 > 1**：命中者必须 `#[repr(C)]`；单字段唯一偏移恒为 0 自动豁免（只报告不判违规）；无内部可变/裸指针字段的多字段结构体不在判据内（无 LTO 重排面）。`audit_volatile_access.py` 为树级发现式硬零；`audit_tlb_receive_order.py` 仍是定点回归锁（4 字段 / 1 函数），属非树级防线，不能证明清单外的新风险；`audit_selftest` 为自测腿；`audit_deadlock_matrix.py` 为附加门禁（锁顺序/中断上下文专项，P-68）。P-61 乙 后 repr(C) 已树级，tlb 仍定点。
- **扫描面 fail-closed（P-81 乙）**：审计脚本的 PASS 出口不得只看「违规数 == 0」，必须同时确认「确实扫到了输入」——树级脚本在扫描面为 0 时返回 2（文案含 `扫描面为 0 (fail-closed, P-81 乙)`）；定点锁由「目标文件/符号缺失 ⇒ 视为违规」承担，产物型由「反汇编为空 ⇒ 视为违规」承担。`host-tests/tests/ci_entrypoint_unified_test.rs` 的 `test_p81_scan_surface_guards_are_wired` 逐脚本钉守卫锚点，缺守卫即红。P-82 乙 把缺口补到非门禁档：`audit_features` / `audit_feature_semantics` / `audit_public_api_docs` / `audit_vacuous_needle` 各自补射程判据并进同一张锚点表 —— 其中 `audit_features` 旧形态在总账 0 条时打印 `PASSED: 0` 并以 0 退出，是最典型的分母自证。
- **`*_t` 后缀棘轮（P-82 丙）**：`audit_c_naming` 对 `*_t` 名字走**棘轮**而非硬零 —— 存量冻结在 `scripts/audit_c_naming.t_suffix_baseline.json`（唯一写入口 `--update-baseline`），只拦新增，改名收缩同样红（否则棘轮会烂）；判据在**名字位置**上做：先剥字符串与行注释，并排除 `vendor/` 与 locked smoltcp；C 标准/ABI 名由 `C_STD_ALLOW` 豁免。不扩成「一律禁止」的实测理由：全树 23 个 `*_t` 里 5 个是测试里的文件名、3 个只在注释里解释 C 兼容、14 个是 ABI 名，一律禁止全是误报。
- **自测分母（P-81 甲）**：`audit_selftest.py` 的 `total = len(results)` 是分母自证形态，故条数由 `test_p81_audit_selftest_denominator_is_pinned` 钉死（新增用例须同步该常量），并断言 `def test_*` 清单与 `results` 清单逐项相等——删用例、写了不跑、点名无实现三种形态都红。
- **退化突变体检（P-81 丙）**：`scripts/tests/audit_mutation_health.py` 是**非常驻门禁**——它不在两档腿清单里（故 §2.2 反向对账不认它），定位为「大改审计脚本之后跑一次」的体检：把 15 个检测器的顶层函数整体替换成恒空 / 恒绿，要求被替换者的自测真红。判据不是「退出码非 0」（自测自己崩掉也非 0），而是**被期望的那条断言真出现在 `❌` 行**；`--inject` 是自证「存活判定不是恒杀」的钩子；条数与清单由 `test_p81c_mutation_health_manifest_is_pinned` 钉死。
- **第三方纯度离线清单（P-82 甲）**：`src/kernel/functions/net/smoltcp.manifest` 是 vendored smoltcp 的逐文件清单（`[base]` 81 条上游原样、`[localized]` 14 条补丁前后双 hash），由 `scripts/vendor_smoltcp.sh manifest <上游 src 目录>` 生成，**门禁只读、永不自动改写**（否则漂移会被洗成基线）。`scripts/audit_smoltcp_purity.py` 日常档零网络：集合一致 → base 逐文件 → localized 逐文件 → 聚合 hash 快判，缺清单 fail-closed 返回 2；上游时效性（该 tag / `.crate` 今天是否仍指向同样内容）只在 `AUDIT_RELEASE=1` 时以 `--require-upstream` 查 crates.io `.crate` 的 cksum 与解包逐文件，**不可达即红、不降级**。旧形态是日常档浅克隆 + ls-remote，不可达降 WARN 会让验证项从 3 条塌到 1 条而收尾仍报「未执行 0」，属读数静默缩水。升级 smoltcp 须同步 `test_p82a_smoltcp_manifest_is_pinned_and_offline` 的 81 / 14 两个常量。

### 2.3 验证门槛

每轮开发完成，**必须全部满足**：

1. **双架构编译**：`./ci/build.sh all` → x86_64 + aarch64 均 0 error / 0 warning。
2. **clippy + fmt**：`bash ci/audit.sh full` 步骤 2 / 2b / 2c → clippy 0 warning（含 pedantic），fmt 0 漂移。
3. 核心审计全部通过：`bash ci/audit.sh full` 全绿；必须写 `full`，裸 `bash ci/audit.sh` 只是 quick，不构成验收。
4. **host-tests**：`make test-host` → 全部通过。
5. **QEMU 集成**：`./scripts/qemu_boot_test.sh all`；boot / 架构改动必跑，其他改动按风险决定；full 档 `all` 另含 **P-62 feature 运行维**（`smp` / `preempt` / `kaslr` / `freg` 各自真构建 + 真启动，断言 capabilities 行恰好翻转该位）与 `lockdep` 构建面（双架构各判 `KERNEL_FEATURES=lockdep` 镜像与复原默认构建都含 `circular dependency` 恰 1 段）。
6. **内核单测**：`make test-kernel-host` → 0 failed。
7. rustdoc 双架构全绿：`make -f Makefile.ci ci-rustdoc`；判据 = `RUSTDOCFLAGS="-D rustdoc::broken-intra-doc-links -D rustdoc::private_intra_doc_links"` 下双架构都跑完再汇总，任一链接错误即红；不加压 `invalid_html_tags` / `invalid_rust_codeblocks`。

**clippy 射程**：pedantic 覆盖内核双架构三成员、`host-tests`（`--all-targets`）、`src/user`（`--workspace`，双裸机三元组，不得带 `--all-targets`）、`src/rust` 壳、`edgine-abi`（独立 workspace，单独点名）；后四树一律 `--no-deps`。feature 维 2b 覆盖 `kernel_test` / `host-test`；fmt 维 2c 覆盖 kernel / host-tests / src/rust / src/user 四 crate。

**clippy 口径**：不是启用所有 lint 组。门禁命令为 `cargo clippy ... -- -D warnings -D clippy::pedantic`；全部 clippy 腿统一另加 10 条显式 `-D`：`clippy::allow_attributes`、`clippy::allow_attributes_without_reason`（与 F9 共同维持当前零 `#[allow]` / `#[expect]` 抑制基线）、`clippy::large_stack_frames`、`clippy::ptr_offset_with_cast`、`clippy::transmute_ptr_to_ref`、`clippy::panic_in_result_fn`、`clippy::unwrap_in_result`、`clippy::todo`、`clippy::unimplemented`、`clippy::dbg_macro`。内核 / host-tests / src/user / feature 维另加 `-D clippy::undocumented_unsafe_blocks`。未全局启用 `restriction` / `nursery` / `cargo`（`cargo` 因 bitflags 多版本误报被移除）；`missing_safety_doc` 由 `-D warnings` 升硬。`mem_forget`（1 处刻意 `PanicGuard` disarm）与 `multiple_unsafe_ops_per_block`（413 处存量）暂不进入当前全仓门禁，新 crate 可按需在 crate 根单独收紧。

> 远程仅 Gitee，无流水线；GitHub workflows 已整目录退役（五份 workflow 只覆盖七门槛的严格子集，且从不触发，属「永不红的平行门禁」；恢复须显式改 `test_github_workflows_stay_retired`），验收以本地 `ci/audit.sh full` 为准。

## 3. 工具链

- Rust 工具链锁定在仓库根 `rust-toolchain.toml`（`nightly-2026-10-02`，含 rust-src / llvm-tools-preview / rustfmt / clippy 与三交叉目标），是唯一来源。
- Edition 2024；目标架构 x86_64（主）+ aarch64（次）。
- `rustfmt.toml` 在仓库根：4 空格缩进 + 垂直尾逗号；kernel / host-tests / src/rust / src/user 统一受检。
- 四份 `clippy.toml` 按树就近生效：`src/kernel` 与 `src/rust` 持内核风格阈值 + `disallowed-types`；`host-tests` 与 `src/user` 只放 `disallowed-types`。四份 `disallowed-types` 同值，是 OnceCell 统一性的唯一执法面。
- `cargo-deny` 配置：`src/rust/deny.toml`（许可证 / 漏洞 / 版本治理）。

## 4. 架构责任分离（核心）

### 4.1 一句话判据

**先判敏感资源与安全边界，再判实现位置：接触硬件 / MMU / 中断 / 上下文切换 / 内核内存 / 敏感 TCB 状态 → privileged；否则 → functions。需要 unsafe 且无法封装为 sound safe API 的机制留 privileged；策略与业务在 functions 以 0 unsafe 实现。**

> “要 unsafe”不等于“整块功能放 privileged”：能由 privileged 提供 safe API 的，机制留 privileged、功能下沉 functions；只有与敏感 TCB 状态必须同锁/同临界区原子操作、且无法安全代理的，才允许“必要同址”并登记。`#![forbid(unsafe_code)]` 是 functions 的构成性红线，不是可评审项。

### 4.2 归属决策树

```
Q0: 该功能 / 状态是否触及敏感资源或敏感 TCB 状态
    （硬件 / MMU / 中断异常 / 上下文切换 / 内核内存 / 内核页表 / 敏感域状态）？
 ├─ 否 → functions（策略 / 业务，0 unsafe）
 └─ 是 → Q1: 能否由 privileged 封装 sound safe API，使功能本身能以 0 unsafe 实现？
       ├─ 能 → privileged 留敏感机制 + safe API；功能 / 策略实现放 functions
       └─ 不能 → Q2: 是否必须与敏感 TCB 状态同锁 / 同临界区原子操作，
                    或处于无法安全代理的上下文（中断 / panic / FFI ABI / self-referential）？
             ├─ 是 → privileged（纵向切片 / 薄层）；同址须按 4.2.2 登记
             └─ 否 → 先补 safe API 缺口；不得因缺 API 把可下沉策略留在 privileged
```

**4.2.1 纵向切片与敏感性准入**

Edgine 采用**纵向切片式、framekernel-inspired** 架构：`privileged` 按子系统内聚为纵向切片，而不是追求 Asterinas 式横向通用 OSTD 层。每个切片必须登记其守住的敏感资源 / 不变量、向 functions 提供的 safe API 面及重评条件；新增切片或向现有切片加入敏感状态，以“是否可能破坏内存安全或 I1–I6”作为准入门槛，不以 TCB 行数比例或 OSTD 纯度一票否决。

**4.2.2 同址例外与登记**

与敏感 TCB 状态必须同锁 / 同临界区原子操作的代码可留 privileged，但分两类登记（登记表在 `docs/explain/explain-framekernel.md`）：

- **必要同址**：拆出会破坏原子性或安全不变量；登记不能拆的理由与触发重评条件。
- **债务同址**：当前同址但技术上可由 safe API + 策略注入下沉；登记所有者、风险与重评触发（如调度器 / EEVDF 运行队列当前按 DECISION-J 留 privileged）。债务同址不是新代码模板，不得作为“机制 / 策略分离已完成”的证据。

**4.2.3 策略注入判据**

策略注入只在同时满足以下条件时采用：策略实现确实可膨胀且可经 sound safe API 表达；机制侧能廉价校验策略输出与回调上下文；接口符合跨层契约。注入不是硬性要求，不同时满足时不要做空壳 trait，也不得保留只有 privileged 单实现的假注入；策略不可用时 privileged 须有 fail-closed 内置回退。跨层接口只传 POD / ID / 快照 / 不透明安全句柄，禁止裸指针、内部锁守卫、内部容器或可变借用；事件分发与处理分离，回调不得在持锁 / 关中断上下文中进入 functions，涉及异步时先归还安全上下文。

**4.2.4 兼容壳与判定口径**

`functions` 中的纯 `pub use crate::privileged::...` re-export 文件是**兼容壳（过渡债务）**，不是 functions 策略实现，也不能作为下沉证据；新增壳必须写明所有者、兼容原因与移除条件，并在触及对应子系统时清理。`docs/explain/explain-framekernel.md` 与 `docs/explain/guide-dev.md` 同步本判据；历史工程文档中的旧严格 Asterinas 判据仅作历史记录。

### 4.3 六条安全不变式

修改 privileged 时必须逐项自检：

| # | 不变式 |
|---|---|
| I1 | 内核态 CPU 状态不可被 functions 篡改 |
| I2 | 内核内存不可被 functions 非法访问 |
| I3 | 用户态 CPU 状态只能通过 privileged 安全入口 |
| I4 | 用户内存只能通过 privileged 安全代理 |
| I5 | 外设 MMIO/PIO 只能通过 privileged 安全代理 |
| I6 | 外设 DMA 不可写入内核内存 |

> 违反任一 = 重新设计，不允许补丁式补救。
>
> 执法点：I1–I5 由 functions crate 根 `#![forbid(unsafe_code)]` + F2 黑名单执法；I6 由 privileged 侧 DMA safe API 的形状（`DmaStream` / `alloc_coherent`）+ F2 执法。六条是设计自检清单，不是逐条断言腿。

## 5. 硬规则（零容忍，违反即拒收）

| # | 规则 | 检查方式 |
|---|---|---|
| F1 | functions 层 0 unsafe | functions crate 根 `#![forbid(unsafe_code)]`（编译期硬执法，局部 allow 不能覆盖） |
| F2 | functions 禁止访问 privileged 内部模块 | `audit_functions_boundary.py` 黑名单 |
| F3 | 新增代码禁止引入模块间循环依赖 | `audit_coupling.py` |
| F4 | privileged 任何 unsafe 位点必须配 `// SAFETY:` 注释 | 块 / impl 由 clippy `undocumented_unsafe_blocks` 检测；fn / trait 由 `missing_safety_doc` 检测；`unsafe extern` / 引用面由 `audit_safety_coverage.py` 判 100%；`audit_safety_debt.py` 硬零对账（full 档） |
| F5 | 双架构编译 0 warning 0 error | `./ci/build.sh all` |
| F6 | 核心审计全部通过 | §2.2 / §2.3 第 3 条 |
| F7 | 中文注释强制 | `audit_comment_language.py` 0 violations |
| F8 | 公共 API 中文文档注释 | 存在性：rustc `missing_docs`；已清零模块写 `#![deny(missing_docs)]`，存量由 `audit_missing_docs_debt.py` 棘轮拦新增；语言面由 `audit_public_api_docs.py` 判 |
| F9 | 禁止死代码抑制与审计逃逸标注 | `audit_dead_code_comment.py`（源码属性 + 构建参数双路）+ rustc `dead_code` lint |

> `// SAFETY:` 必须紧邻 unsafe 位点的上一行；这是项目约定，严于 clippy 允许空行间隔的判据。
>
> **死代码零容忍**：新增代码和预存代码一律禁止任何形式的死代码注释 / 抑制（`dead_code` / `unused*` 族），无豁免；硬件规范常量必须通过实现使用路径消除，不得靠标注续命。

### 5.1 F9 禁用清单（零容忍）

| 类别 | 禁用形态 | 判定 |
|---|---|---|
| 死代码族 | `#[allow(dead_code)]` / `#[allow(unused…)]` / `#[expect(同族)]` / crate 级 `#![allow(unused…)]` | 硬零（0 处） |
| 抑制包裹 | 用 `#[cfg_attr(<任意条件>, allow(dead_code / unused…))]` 或宏、属性间接包出上述形态 | 同死代码族，硬零 |
| 审计豁免标签 | 任何 `#[allow(missing_docs)]` / `#[expect(missing_docs)]`（`doc` 族同义） | 禁止 |
| 构建参数 | `-A dead_code` / `-A unused*` / `--cap-lints allow`；扫描面 = `ci/`、`scripts/`、`Makefile*`、`.cargo/config.toml` | 硬零（0 处） |
| clippy / rustc lint | `#[allow(clippy::…)]` / `#[expect(clippy::…)]` / `#[allow(<rustc lint>)]` | 只允许侧车已登记形态；新增即红 |

- **本文不抄录数量**：权威读数 = `scripts/audit_dead_code_comment.baseline.json` 的 `totals`；`--update-baseline` 是唯一写者。
- **消除方式**：实现使用路径 / 移入测试模块 / 用实现消解常量；不是再加一层标注，也不是扩大基线。
- **侧车收缩**：清理抑制时用 `--update-baseline` 收缩快照，与源改动同批提交；某族清零后转硬零，不再进基线。

> 编码规范（建议性）见 `docs/explain/spec-engineering.md`；软规范不是拒收条款。

## 6. 文档规范说明

| 目录 | 放什么 | 格式 / 状态 | 同步要求 |
|---|---|---|---|
| `docs/plan/` | 任务规划 | 结构化：`描述：` + `方案：` + `状态：[]/[X]` + 可选 `详情：` | 记录执行当时的代码形态，不要求路径新鲜；§9.2 要求同步状态标记 |
| `docs/design/` | 子系统设计立场：演化成什么样、为什么 | 自由描述；禁用结构化字段与状态标记 | 稳定内容落地后迁入 `explain/`，设计文档本体保留 |
| `docs/explain/` | 项目引导、架构与现状解释 | 自由描述；禁结构化字段 | **必须与代码同步** |
| `docs/report/` | 一次性结果报告：诊断 / 审计 / 评估 / 测试 / 性能 | 自由描述；正文只读 | 需修订时先申请授权；以追加修订记录或新开文档落地，不改既有正文 |
| `docs/plan/archive/` | 历史快照 | 保留所有历史格式（含日期） | 不再修改 |

- **同步范围**：只有 `docs/explain/`、`docs/design/` 与根文档（`AGENTS.md` / `README.md` / `README.en.md` / `docs/README.md`）必须与代码同步；`docs/plan/`（含 archive）与 `docs/report/` 不要求路径新鲜。由 `tools/check_doc_paths.py` 在 `ci/audit.sh full` 步骤 2g 阻断。
- **核心原则**：文档状态由 git 提交历史承载（`git log -- <path>` / `git blame`），不在文档内写日期；文件名不带日期前缀。

## 7. Git 规范

### 7.1 Commit 规范

- **主题行**：命令式，≤ 72 字符；常用前缀 `Fix` / `Add` / `Remove` / `Refactor` / `Rename` / `Implement` / `Enable` / `Clean up` / `Bump` / `docs` / `test` / `build` / `chore`；也使用 `type(scope): 描述`（如 `feat(net): W4.2.3 socket_open_stub Tcp/Udp 实装`，描述用中文）。

### 7.2 PR 规范

- 一个 PR 一个主题；合并前必须通过 §2.3 七门槛；TCB 占比上升需说明原因与后续降低计划；新增 privileged unsafe 块需多名 reviewer。

### 7.3 Remote 操作约定

任何 `push` / `pull` / `fetch` / `clone` 前，必须先查询当前状态，遵循用户实际配置：

1. `git remote -v`：remote 名与 URL。
2. `git branch -vv` + `git status`：当前分支、上游、工作区、ahead/behind。
3. `git symbolic-ref refs/remotes/<remote>/HEAD`（如配置）或 `git remote show <remote>`：远程默认分支。
4. `git log --oneline @{u}..`：未推送提交。

**禁止预设**：不要假定 remote 必须叫 `origin`、默认分支必须叫 `main`、推送策略必须 rebase；也不得硬编码 `git push` / `git pull --rebase`。用户未配置的项，提问，不假设。

**常设授权（2026-12-10）**：本项目 `main` 的常规提交无需逐次征询即可推送。条件：已通过 §2.3 七门槛、提交信息用中文 `type(scope): 描述`、`main` 与上游 fast-forward。以下仍须明确同意：`--force` / `--force-with-lease` 等历史重写、`--no-verify` 绕过 pre-push、删除或改写远端分支 / 标签、修改 remote 配置。

**pre-push 门禁**：`git push` 会先执行 `scripts/git-hooks/pre-push` 的双架构构建门禁；耗时增加属正常。被拒时读 `other/build/log/prepush_*.log` 定位，不得以 `--no-verify` 绕过了事。安装一次：`cp scripts/git-hooks/pre-push .git/hooks/pre-push && chmod +x .git/hooks/pre-push`。

**流程**：查询 → 确认策略与目标分支 → 按实际配置执行；不要套用固定命令模板。

## 8. 测试规范

- 每个 bug 修复加回归测试（附 issue 引用）；测用户可见行为 / 公共 API，不测内部实现。
- 修改跨模块接口必须补 `host-tests` 集成测试；公共 API 必须有单元测试（no_std 单元 + host-tests 集成）。
- **非 happy path**：新增 / 修改公共 API 的测试至少覆盖一个失败形态——零长 / NULL、越界与带长度字段的加法回绕、值-结果参数容量小于实际长度（截断）、错误分支或并发面。只有成功路径不构成完成。
- **可证伪**：bug 修复的复现测试须在缺陷存在时（或注入缺陷后）真红，修复后真绿；提交说明记录负控制读数。仅“修复后通过”不是回归证据。
- **性能是测试腿，不是相对阈值**：每项一个绝对预算 `budget_ns_per_op`（`host-tests/benches/baseline.json`，由 `scripts/record_bench_baseline.py` 按“k 次采样中位 × 10 向上取整到两位有效数字”钉下），判定在 `host-tests/tests/perf_metric_test.rs`；`make -f Makefile.ci ci-bench` 与 `bash ci/audit.sh full` 步骤 2f 执行。算法 / 依赖 / 工具链升级后用 `make -f Makefile.ci ci-bench-record` 重录；不用“与单份基线比 15%”的相对判据。

## 9. 预存问题处理

### 9.1 决策灰色地带

遇到方案 A vs B 选择时，AI 应停下询问用户而非自行选择（属“决策者”职责）。**绝不盲从 Linux 实现**（§11.1 强调）。

### 9.2 文档与代码不同步

代码实装完成但 plan 状态仍标 `[]` 或未更新时，视为预存问题，立即同步：`grep` + `git log` + 改 `[X]` + 重跑 §2.3 验证门槛。

### 9.3 死代码零容忍

新增代码和预存代码一律禁止任何类型的死代码注释（`#[allow(dead_code)]` 等），无豁免。硬件规范常量必须通过实现使用路径消除。见 §5 F9。

## 10. 源码调研要求（强制流程）

> 与 §11.1 联动：先思考，再调研，再规划，再施工。

### 10.1 调研范围

开始实施前，必须调研与工程相关的源码，形成可追溯的认知：

- **直接相关**：要改的源文件、所在目录、相邻模块。
- **依赖**：被调用方、其所在子树的公开 API。
- **约束**：§4.3 六条安全不变式、§5 F1–F9、`docs/explain/spec-engineering.md`。
- **相似工程**：`git log --oneline -- <related_path>`。
- **设计文档**：`docs/explain/` 相关章节。

### 10.2 认知构建要求

用 `grep` / `glob` / `read` 系统性搜索；跟踪关键类型 / 函数 / 常量的定义与所有使用点；理解调用关系与依赖方向；识别与现有规范 / 规则的冲突；不清楚就问，不假装理解。

### 10.3 规划与施工

- **计划**：基于认知写简要计划：步骤 + 验证项。
- **施工**：外科手术式修改（§11.2）。
- **同步**：文档与代码同步（§9.2）。

### 10.4 跳过调研的后果

跳过调研直接施工 → 高概率违反 F1/F2/F4；设计冲突的重做成本远大于调研成本。源码调研是前置门槛，不是可选步骤。

## 11. AI 行为准则

> LLM 通用行为准则；与项目规则冲突时，以项目规则为准。

### 11.1 编码前先思考

**不要假设。不要掩饰困惑。明确呈现权衡。**

- 明确写出假设；不确定就提问；存在多种解释时先列出，不默默选择。
- **架构关键路径**（调度器 / 同步原语 / 安全敏感模块 / TCB 边界）或**工程复杂度有二义性**（“最小 demo 还是工业级实装”）：必须先问用户选 A（简约）还是 B（相对完整），给出复杂度估算 / 验证成本 / 后续扩展难度 / 与 §2.3 的契合度；用户可明确说“用 A 即可”跳过。
- **长远视角**：分析是否为内核长期演进的最优解，而非只满足当下需求的最短路径。
- **业界参考**：参考 Linux / Redox / seL4 / Asterinas / Genode 的处理方式，吸纳已验证的设计优点，结合 Edgine 约束独立推理；不盲从。

### 11.2 外科手术式修改

**只改必须改的内容，只清理你自己造成的问题。**

- 不“顺手优化”相邻代码、注释或格式；不重构没有坏掉的部分；保持现有风格，即使你个人会写成别的样子。
- 发现无关预存问题：不顺手修、不删除；按 §11.5 记录到 `docs/plan/` 后继续当前任务。只有影响本次改动正确性 / 安全性，或用户明确要求时才停下询问。
- 检验标准：每一行改动都应当能直接追溯到用户请求。

### 11.3 简约实现为默认 + 显式询问前置

**默认路径：在保证质量的前提下采用简约实现。任何超出最小可行解的复杂度，都需在代码中以 `SIMPLIFIED` 注释标记。**

- 不为单次使用的代码创建抽象；不为“将来可能用到”预留扩展点；不加超出当前需求的功能、可配置性、灵活性。
- 三行重复代码优于一个过早抽象；自问“一个资深工程师会认为这太复杂了吗？”；如果你写了 200 行，但 50 行就够，就重写。
- **`SIMPLIFIED` 注释格式**：`// SIMPLIFIED: <具体简化点>; <影响面>; <何时需扩展>`，直接放在被简化代码上方。触发场景：跳过错误处理路径 / 合并分支 / 硬编码魔法数 / 省略 trait 抽象 / 简化为 if-else 而非 match / 复用其他模块内部接口 / 暂用全局可变替代局部状态。仅写“简化实现”或“TODO 完善”不合格。
- **“相对完整”的定义**：代码逻辑稳定且相对可靠完备——路径 / 边界 / 错误分支完整闭合、具备单元测试覆盖、可长期稳定运行；不追求“工业级功能最全”或“对齐 Linux 全部语义”。
- **禁止事后自圆其说**：已按 A 施工后才发现“应该选 B”，必须登记为预存问题（§9.2），不擅自追加范围。
- **判断口诀**：实验 / 原型 / 验证工程 → 默认 A，无需询问（核心子系统关键决策除外）；生产 / 架构 / 长期演进 → 即使默认 A 也必须询问（用户可显式说“用 A 即可”跳过）；不确定 → 询问。

### 11.4 目标驱动执行

先定义成功标准，再循环推进，直到验证通过。把任务转换成可验证的目标：添加校验 → 先为非法输入写测试；修复 bug → 先写复现测试；重构 → 改动前后测试都通过。

成功标准的强度与 §11.3 的实现路径联动：简约路径可以是“功能 demo + 核心测试通过”；相对完整路径需加压性能基准 / 全 syscall 兼容等。但 **§2.3 七门槛是底线，任何路径都不可豁免**。

### 11.5 工程外问题代码处置

- **工程外问题（含新发现的预存问题）**：默认记录到 `docs/plan/`，不擅自修复、不擅自删除、不阻塞当前任务。属于当前任务的，追加到当前 plan；不属于的，另开 plan 条目或文档。写清位置、影响、建议处置，状态标 `[]`，并在回复中给出路径。
- **例外**：若该问题直接影响本次改动的正确性或安全性，或用户明确要求本轮处理，才停下询问是否纳入本轮。
- **本次改动直接导致的遗留项**：必须本轮修复，不需询问。

### 11.6 AI 输出自审查清单

提交给用户前，AI 必须先对照自审；合并前再经用户终审：

- **架构合规**：未越过 F1–F9，未引入 functions unsafe。
- **安全注释**：privileged `unsafe` 位点都有 `// SAFETY:`。
- **决策溯源**：关键设计选择有 commit 消息或 plan 文档记录。
- **测试覆盖**：新增代码有单元测试，跨模块接口有集成测试。
- **文档同步**：API 改动对应 `docs/explain/` 或 `docs/plan/` 更新。
- **不留 TODO**：无未处理 TODO。
- **风格一致**：命名 / 注释 / 格式符合 `docs/explain/spec-engineering.md`。
- **不盲目重构**：未对用户未要求的部分做“顺手优化”。

---

**检验标准**：diff 中不必要的改动更少；因过度复杂而返工的次数更少；澄清性问题出现在实现之前，而不是出错之后。
