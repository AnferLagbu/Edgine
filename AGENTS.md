# AGENTS.md

> Edgine 内核工程 agent 工作指南.
>
> **硬规则**: 见 [§5 硬规则（零容忍）](#5-硬规则零容忍违反即拒收). 违反任一即拒收 PR.
>
> **必读** (开始任何任务前): 本文件 + `docs/README.md` + `docs/explain/` 下所有文档.
>
> **文档保护**: 未经用户明确授权, AI/agent **禁止**私自改动本文档 (`AGENTS.md`); 需修改时先请示, 获授权后再动.
>
> **关联文档**: `docs/README.md`（文档格式规范）/ `docs/explain/spec-engineering.md`（编码规范，权威规则）/ `docs/explain/`（架构与子系统文档）

## 1. 仓库布局

| 目录 | 用途 | 维护者 |
|---|---|---|
| `src/kernel/privileged/` | TCB 子树（允许 unsafe，硬件抽象） | 用户 决策 / AI 实施 |
| `src/kernel/functions/` | 100% safe Rust 子树（策略与业务） | 用户 决策 / AI 实施 |
| `src/kernel/functions/net/smoltcp/` | smoltcp vendored（3rd-party，锁定） | 升级时 用户 授权 + AI |
| `src/user/`, `src/rust/`（含 `edgine-abi` ABI 常量单源） | 用户态程序与 ABI 常量单源 | AI 实施 / 用户 审查 |
| `host-tests/` | 主机端单元/集成测试（no_std + std） | AI 实施 / 用户 审查 |
| `docs/plan/` | 工程与任务计划 | 用户 决策 + AI 撰写 |
| `docs/design/` | 目标架构设计（子系统的设计立场文档，指向长期演化目标） | 用户 决策 + AI 撰写 |
| `docs/explain/` | 项目引导与解释 | 用户 决策 + AI 撰写 |
| `docs/report/` | 生命周期内的结果报告（诊断/审计/评估/测试/性能），作为制定计划与修复工程的输入；正文只读（修订规则见 §6） | 用户 决策 + AI 撰写 |
| `scripts/`, `ci/`, `tools/` | 工具与 CI 脚本 | AI 实施 / 用户 审查 |

> **项目分工**: 用户 负责方向决策与边界约束，AI（LLM agent）负责具体实施. 见 §9.1.

## 2. 构建与测试

### 2.1 构建命令

```bash
./ci/build.sh all                  # x86_64 + aarch64, 0 error / 0 warning
./ci/build.sh x86_64              # 单架构 (开发时)
make test-host                     # host-tests
make test-kernel-host              # 内核单元测试 (host 侧 #[cfg(test)] 内联用例)
./scripts/qemu_boot_test.sh x86_64 # QEMU 集成 (改动 boot 时必跑)
```

> **pre-push 双架构构建门禁**（根治"只验单架构推送"漏验，如 dda7b653 案）：`scripts/git-hooks/pre-push` 在每次 `git push` 前强制 `boot_module_build aarch64` + `boot_module_build x86_64`，任一失败即拒绝推送（日志 `other/build/log/prepush_*.log`）。克隆仓库后安装一次：`cp scripts/git-hooks/pre-push .git/hooks/pre-push && chmod +x .git/hooks/pre-push`。**该门禁只是最低构建线，不替代 §2.3 七条全门槛**；紧急绕过 `git push --no-verify` 须知情且经 用户 同意。

> **用户态产物按架构分目录**（S-6 三条防线）：产物落 `other/build/<arch>/user/`，两架构互不覆盖。**D4 严格零嵌入后内核镜像不再 `include_bytes!` 任何用户态字节**——init / initramfs cpio / wasm 桩一律由引导器作 **boot-module** 交付（x86_64 GRUB `module2` → multiboot2 tag 3；aarch64 QEMU `-initrd` / U-Boot extlinux `initrd` 行 → DTB `/chosen` 的 `linux,initrd-start/end`），内核经 `privileged::boot::initrd_blob()` 取当前有效区（与引导窗相交时已被 PMM 早期搬移到互斥新址）。三层防线缺一不可：`scripts/qemu_boot_test.sh` 启 QEMU 前跑 `scripts/verify_image_arch.py`（**硬判据 = 产物 ELF 头 `e_machine`**；「镜像逐字节包含产物」自零嵌入起降为**信息提示**——不含即合规，`kernel.flat` 尺寸**不是**架构判据），不符即 fail；内核侧 `privileged::proc::elf::verify::EXPECTED_E_MACHINE` 只接受本编译期目标架构的 ELF；`src/kernel/build.rs` 的 `cargo:rerun-if-changed` 必须给**绝对路径**（相对路径以包根 `src/kernel` 为基准，与 `include_bytes!` 不同源，会静默失效）——该防线现只作用于唯一仍嵌入的产物 `other/build/x86_64/stage1.bin`（x86_64 引导码，非用户态）。工具自测：`python3 scripts/tests/verify_image_arch_selftest.py`。

> **内核产物按架构分目录**（P-10，与 S-6 同构）：`kernel.bin` / `kernel.flat` / `kernel-aarch64.img` / `kernel.map` / 中间 `.o` / `stage1.bin` / ISO 一律落 `other/build/<arch>/`，两架构互不覆盖。由此 `./ci/build.sh all` **两个架构都链接**（aarch64 的链接期错误不再被「只链主架构」掩盖），FP-06 审计（`scripts/audit_aarch64_kernel_fp_free.py`）直读 `other/build/aarch64/kernel.bin`，不再有「先跑 `./ci/build.sh aarch64`」的顺序耦合；为共用路径设计的 `arch-switch-clean` / `log/.arch` 戳记 / `sync_make_state` 三重补丁随之退役。产物**内容**自检仍由 `verify_image_arch.py` 承担。

### 2.2 核心审计脚本（硬规则门槛）

| 脚本 | 作用 | 对应 §5 硬规则 | CI 门禁 |
|---|---|---|---|
| `audit_functions_boundary.py` | functions 边界（privileged 内部模块 / 裸指针解引用 / 子模块非白名单依赖）+ 顶层 re-export 强制；**unsafe 关键字面不在本腿射程**，由 functions crate 根 `#![forbid(unsafe_code)]` 编译期执法 | F2（F1 由 `forbid` 执法） | 强制 |
| `audit_safety_coverage.py` | privileged 的 `unsafe extern` / 引用面 SAFETY 100% 覆盖（块 / fn / impl / trait 四面交 clippy，见下「F4 执法分工」） | F4 | 强制 |
| `audit_safety_debt.py` | clippy `undocumented_unsafe_blocks` 读数（块 / impl 两面）与机器派生侧车双向对账；四树存量已清零（侧车 `totals` 0 处 / 0 文件 / 0 键、`entries` 空）⇒ 本腿已是**硬零门禁**，任何新增位点即红 | F4 硬零 | 强制（full 档） |
| `audit_deadlock_matrix.py` | 锁顺序 + 中断上下文 + 递归锁检测 | 附加门禁（锁顺序/中断上下文专项，P-68） | 强制 |
| `audit_coupling.py` | 跨模块循环依赖（边 = 声明级 `use` / `pub use`，含跨行语句；非 use 行的限定调用不成边，P-73） | F3 | 强制 |
| `audit_comment_language.py` | 中文注释强制 | F7 | 强制 |
| `audit_c_naming.py` | C 命名规范（C 类型后缀 / kmalloc-kfree 位置）；函数名 snake_case 由 rustc `non_snake_case` 执法，不在本腿射程 | 附加门禁 | 强制 |
| `audit_repr_c.py` / `audit_volatile_access.py` / `audit_static_mut.py` | repr(C) 字段错位 / volatile 访问 / static mut 防线 | 附加门禁 | 强制 |
| `audit_orphaned_init.py` | 孤儿 init 编排入口（`no_mangle` + 零调用 + 体内聚合 ≥2 项 init） | 附加门禁（F9 配套，P-8） | 强制 |
| `audit_unwired_pub_fn.py` | 未接线 syscall 编号（R2 CRITICAL）；零引用 pub fn（R1）仅报告 | 附加门禁（F9 配套，P-13） | 强制（R2） |
| `audit_dead_code_comment.py` | F9 全仓执法：死代码抑制（allow/expect 的 `dead_code`/`unused*` 族）硬零 + 构建参数层逃逸口（`-A dead_code` / `-A unused*` / `--cap-lints allow`）硬零 + clippy 与一般 rustc lint 抑制对机器派生侧车基线双向对账 | F9 | 强制 |
| `audit_public_api_docs.py` + `audit_missing_docs_debt.py` | F8 两层执法：**语言面**（中文 doc 是否存在，`privileged/` 可达公共 API，默认面硬零 + impl 面对账）由前者判；**存在性面**由后者取 rustc `missing_docs` 编译器读数与存量债册棘轮对账（只拦新增）。已完成补写的模块改在文件内写 `#![deny(missing_docs)]`，由门槛 1/2 直接硬执法 | F8 | 强制（full 档） |
| `audit_tcb_ratio.py` | TCB 占比统计（软 < 64%）| 软约束 | 报告 |

> **附加门禁**：C 命名 / repr(C) / volatile / static_mut / orphaned_init / unwired_pub_fn / `audit_deadlock_matrix`（锁顺序与中断上下文专项，P-68）已接入 CI 强制，但不占 §5 的 F1-F9 零容忍编号（属内存/风格/并发正确性专项防线，映射 I2/I5/I6 不变式与 `docs/explain/ref-lock-order.md` 的锁序约束；orphaned_init 与 unwired_pub_fn 属 F9 死代码与接线断点的专项，后者仅 R2 未分发 syscall 编号阻断，R1 存量零引用名单待逐项甄别后开 `--strict`）。OnceCell 统一性**不占审计腿名额** —— 由四树 `clippy.toml` 的 `disallowed-types` 在既有 clippy 腿内执法（见下「退役与收敛」）。
> **完整清单**：仓库共 27 个 `audit_*.py`（受控文件实测口径：`scripts/` 24 + `scripts/tests/` 2 + `tools/audit_unsafe.py` 1；本表为常用核心门禁项，非穷举）. `block_registration`(I-43) / `tlb_receive_order`(S-14) / `aarch64_kernel_fp_free`(FP-06) 等专项亦在 `ci/audit.sh` 强制但未列入本表; P-49 收口后另有一组**仅 `full` 档执行**的存量审计腿接入 `ci/audit.sh` 步骤 2e（单源清单 = `AUDIT_REQUIRED_LEGS_FULL`，P-59 追加第 9 条、P-79 追加第 10 条、C1 追加第 11 条，门禁健康度收敛批4 以 `audit_safety_debt` 置换退役的反向依赖腿后共 11 条腿）——阻断腿 `audit_implicit_deps` / `audit_feature_semantics` / `audit_safety_debt`（clippy SAFETY 读数与侧车双向对账，存量已清零 ⇒ 硬零）/ `audit_safety_content`（SAFETY 理由**内容面**：禁占位短语 + 空泛形态，纯文本扫描 `src/kernel`、存量棘轮）/ `audit_public_api_docs` / `audit_missing_docs_debt` / `audit_smoltcp_purity` / `scan_obsolete_naming`（受控文本全量扫描，含 `Makefile` / `.asm`；`docs/plan` 与 `docs/report` 历史面 KEEP）/ `audit_vacuous_needle`（恒真反向针形态腿，P-79）+ 自测腿 `audit_implicit_deps_selftest` / `audit_selftest`；`tools/check_doc_paths.py`（文档路径新鲜度，非 `audit_*.py` 族）亦已接入 `full` 档步骤 2g 阻断腿——校验反引号与 markdown 链接两形态源码引用，设计册计划新建路径按 git 全历史零命中免报（#255）.
> **定点锁口径**（P-50 甲 / P-61 乙 / A-4 丁 更新）：`audit_repr_c.py` 已转为**树级发现式**——扫描 `src/kernel`（排除 vendored `smoltcp`）全部 `pub struct`，体内字段含 `UnsafeCell<` / `Cell<` / `NonNull<` 且**多字段**者必须带 `#[repr(C)]`；单字段唯一偏移恒为 0、无重排面，自动豁免（不设人工注册表）。原 2 个钉死条目保留为显式底线。`audit_volatile_access.py` 原为**定点回归锁**（4 字段 / 1 函数），A-4 丁（#124）已转为**树级发现式硬零**——扫描 `src/kernel`（同一 `smoltcp` 排除面）全部 struct 的 `Cell` / `UnsafeCell` 字段，标量载荷必须走 `read_volatile` / `write_volatile` 或 `addr_of!` / `as_ptr` 地址形态，单字段 / 泛型 / 原子 / 对象级载荷结构化豁免，不设人工注册表、不设存量基线（与 `audit_repr_c.py` 同构）。P-61 登记的 23 个 UnsafeCell 字段 / 44 个 `.get()` 访问点 / 14 个文件候选已在首轮全量合规（终态扫描面 606 `.rs` / 811 struct / 28 个内部可变单元字段，标量受检 7）。`audit_tlb_receive_order.py` 仍为**定点回归锁**（1 函数），只能证明清单内条目未丢调用次序，同类的**新**风险点不会被发现——定位为「定点回归锁，非树级防线」.
> **F8 射程口径**（P-60 甲）：F8 的**编译器面** = rustc `missing_docs`，由 `audit_missing_docs_debt.py` 对 `src/kernel` 三个 workspace 成员取数；**语言面** = `audit_public_api_docs.py` 只判 `privileged/` 可达公共 API。`host-tests` / `src/user` 两树**不在 F8 射程**（口径裁定，非漏接；原第三树 kani-harness 已整树退役）。OnceCell 统一性面现由四树 clippy 配置的 `disallowed-types` 执法（见下「退役与收敛」）。
> **F4 执法分工**（门禁健康度收敛 批3–批5g，D-5 乙）：SAFETY 注释要求按 unsafe 形态分面执法，不再由单一自建脚本宣称「privileged 全部 unsafe 100% 覆盖」——① **unsafe 块 / unsafe impl**：clippy `undocumented_unsafe_blocks`（allow-by-default，且**不豁免 auto trait**）。批5a–5g 已把四树存量逐树补写完毕（棘轮读数 399 → 287 → 261 → 236 → 182 → 109 → 58 → **0 处 / 0 文件 / 0 键**，侧车 `entries` 清空），故 `src/user`（批5b）/ `host-tests`（批5c）/ 内核双架构（批5g）三树 clippy 腿与 2b feature 维**均已显式带 `-D clippy::undocumented_unsafe_blocks`**（`ci/audit.sh` 四个执法点；该 lint 默认 allow，单靠 `-D warnings` 升不动它）。`audit_safety_debt.py` 仍以 `-W` 取七腿位点并集与机器派生侧车双向对账，但债册已空 ⇒ 本腿转为**硬零门禁**：任何新增位点都是 `over`，无存量可豁免。② **pub unsafe fn / unsafe trait**：clippy `missing_safety_doc`（默认 warn，四树 clippy 腿均带 `-D warnings` ⇒ 已是硬错）。③ **`unsafe extern "C"` 块与函数指针类型等引用面**：clippy 两个 lint 都不报（生态缺口），由 `audit_safety_coverage.py` 判 100%（实测 146 处 = extern 127 + 引用 19，缺 SAFETY 0）。「SAFETY 紧邻上一行」是项目约定，严于 clippy 判据（后者接受空行间隔）。
> **退役与收敛**（门禁健康度收敛 批4；判据 = 「有比项目自建门禁更好的 rust 生态检查工具即为不必要」）：**三条自建腿整腿退役** —— ① 6 安全不变式断言腿：I1–I5 已由 functions crate 根 `#![forbid(unsafe_code)]` 与 F2 黑名单执法，I6 的检测模式全仓零命中（结构恒真），真实执法面见 §4.2；② OnceCell 统一性腿：四树 clippy 配置的 `disallowed-types = ["spin::Once", "spin::OnceCell"]` 覆盖同判据且更强（编译期解析真实类型路径，优于正则文本近似），删腿不删防线；③ privileged→functions 反向依赖腿：P-71 拆 crate 后 `crate::functions` 在 privileged crate 内不可解析，判据结构恒真，其两个分类器已原样迁入 `audit_implicit_deps.py`（输出逐字节一致）。**三处部分收敛**（删重复面、留生态缺口面）：`audit_functions_boundary.py` 删 unsafe 关键字面（交 `forbid`）、`audit_c_naming.py` 删函数名驼峰面（交 rustc `non_snake_case`）、`audit_safety_coverage.py` 与 `tools/audit_unsafe.py` 删块 / fn / impl / trait 四面（交 clippy，见上）。**两条不可替代**：`audit_deadlock_matrix.py`（锁序 + 中断上下文）与 `audit_dead_code_comment.py`（F9 侧车双向对账 + 构建参数层逃逸口，clippy 不扫构建脚本）。kani-harness 整树退役：其 crate 因 `WasmError → Errno` 的 `From` impl 跨 crate 不可解析而 E0433，四条 wasm/leb128 证明长期不可跑，且 `make test-kani` 不在七门槛内、无 CI 接线；验证工具选型另议。

### 2.3 验证门槛

每轮开发完成，**必须** 全部满足：

1. 双架构 `cargo check --release` 0 error / 0 warning
2. clippy 0 warning + `cargo fmt --check` 0 漂移（判据 = `ci/audit.sh` 步骤 2 / 2b / 2c 全绿）。**pedantic 维**（`-D warnings -D clippy::pedantic`）覆盖内核双架构三成员 + `host-tests`（`--all-targets`）+ `src/user`（`--workspace` 覆盖全部成员（清单单源 = `src/user/Cargo.toml` 的 `[workspace].members`）、双裸机三元组、**不得**带 `--all-targets`）+ `src/rust` 壳 + `edgine-abi`（独立 workspace，须单独点名）；后四树腿一律 `--no-deps`（P-63 甲，存量清零读数 host-tests 1199 → 0 / src/user 444 → 0 双架构即该腿负控，不得以 `#[allow(clippy::…)]` 回退，见 §5 F9）。**feature 维**（2b）覆盖 `kernel_test` / `host-test`；**fmt 维**（2c）覆盖 kernel / host-tests / src/rust / src/user 四 crate（见 §3）
3. 核心审计全部通过（见 §2.2；判据 = 本地 `bash ci/audit.sh full` 全绿。**档位必写**：脚本缺省档是 `quick`，而 `quick` 在步骤 2c 后即退出，不含 2d（内核 release 维 compile-only：测试维 + feature 维）、2e（P-49 存量审计腿）、2f（性能指标测试腿）、步骤 3（Lockbud）、步骤 4（QEMU），故裸命令 `bash ci/audit.sh` 不构成验收依据；`make -f Makefile.ci ci-audit` 亦调 `full`，与本条同源。远程仅 Gitee、无流水线配置，`.github/workflows/*` 从不触发，故不再作为验收依据）
4. host-tests 全部通过
5. QEMU 集成测试通过（如改动 boot/架构相关；full 档 `qemu_boot_test.sh all` 另含 **P-62 feature 运行维**：`smp` / `preempt` / `kaslr` / `freg` 各自以 `KERNEL_FEATURES` 真构建 + 真启动并断言启动日志 capabilities 行恰好翻转该位，默认构建四 feature 全 off，跑完复原默认构建；**第五项 `lockdep` 判据在构建面**——`scripts/lockdep_feature_probe.sh` 双架构各判一次「`KERNEL_FEATURES=lockdep` 镜像与复原后的默认构建都含探针串 `circular dependency` 恰 1 段」（A-1 全量常开后默认构建即检测构建，默认侧期望由 0 重指为 1），两侧都判；该行不含 lockdep 位，故 capabilities 行不能作它的运行凭据）
6. host 侧内核单元测试 0 failed（`make test-kernel-host`，等价 `cd src/kernel && cargo test --features host-test --lib`）
7. rustdoc 双架构全绿（`make -f Makefile.ci ci-rustdoc`；判据 = `RUSTDOCFLAGS="-D rustdoc::broken-intra-doc-links -D rustdoc::private_intra_doc_links"` 下 x86_64 与 aarch64 两腿都真跑完再汇总退出码，单腿红即整条红；不加压 `invalid_html_tags` / `invalid_rust_codeblocks`，与 `.github/workflows/ci-lint.yml` 的 policy 行同面）

## 3. 工具链

- **Rust 工具链** 锁定在仓库根 `rust-toolchain.toml`（`nightly-2026-10-02`，含 rust-src / llvm-tools-preview / rustfmt / clippy 与三交叉目标；CI 与本地均以该文件为唯一来源）
- **Edition：** 2024
- **目标架构：** x86\_64（主）+ aarch64（次）
- **`rustfmt.toml`：** 仓库根 `rustfmt.toml`（4 空格缩进 + 垂直尾逗号；kernel / host-tests / src/rust / src/user 统一受检）
- **Clippy 配置：** 四份，按树就近生效（D-2 甲・每树最小化，不做 `CLIPPY_CONF_DIR` 统一）：`src/kernel/clippy.toml` 与 `src/rust/clippy.toml` 持内核风格阈值（cognitive-complexity 25 / type-complexity 250 / too-many-lines 100 / trivial-copy-size-limit 16）+ `disallowed-types`，后者同时被壳腿与独立 workspace 的 `edgine-abi`（按祖先目录回退）读到；`host-tests/clippy.toml` 与 `src/user/clippy.toml` **只放 `disallowed-types`**，不引入阈值（本树此前从未受其约束，引入会冒出未知存量）。四份的 `disallowed-types` 同值，是 OnceCell 统一性的唯一执法面
- **`cargo-deny` 配置：** `src/rust/deny.toml`（许可证/漏洞/版本治理）

## 4. 架构责任分离（核心）

### 4.1 一句话判据

**要 unsafe 吗？要 → privileged。不要 → functions。涉及硬件/MMU/中断/上下文切换？→ privileged。纯算法/策略/业务？→ functions.**

**归属决策树（2026-09-11 依 Asterinas framekernel 标准补全，TCB 最小化关键）**：

```
Q1: 该功能必须 unsafe 吗（直接碰硬件/页表/裸内存）？
 ├─ 否 → functions（纯策略/功能）
 └─ 是 → Q2: 它是"机制"还是"功能"？
       ├─ 机制（页表/上下文切换/寄存器原语/同步/安全代理）→ privileged
       └─ 功能（驱动/文件系统/网络栈/进程/信号/syscall）→ Q3
             Q3: 能否封装为 safe API 供 functions 用？
              ├─ 能 → privileged 留机制原语 + 封装 safe API（IoMem/IoPort/
             │        DmaStream/UserPtr），功能实现在 functions（0 unsafe）
              └─ 不能（self-referential / FFI ABI / 中断上下文）→ privileged 薄层
```

> 要点：**"要 unsafe" ≠ "放 privileged"**。驱动等要 unsafe 的**功能**应由 privileged 封装 safe API 后实现在 functions——这是 Minimalism 准则（TCB 最小化）的落地关键。

### 4.2 6 安全不变式

修改 privileged 时必须逐项自检（详见 `docs/explain/explain-framekernel.md` 与 `docs/explain/spec-engineering.md`）：

- **I1** 内核态 CPU 状态不可被 functions 篡改
- **I2** 内核内存不可被 functions 非法访问
- **I3** 用户态 CPU 状态只能通过 privileged 安全入口
- **I4** 用户内存只能通过 privileged 安全代理
- **I5** 外设 MMIO/PIO 只能通过 privileged 安全代理
- **I6** 外设 DMA 不可写入内核内存

> **执法点口径**（门禁健康度收敛 批4，D-6 甲）：I1–I5 的硬执法在编译期与声明期 —— functions crate 根 `#![forbid(unsafe_code)]`（functions 写不出任何 unsafe，故无法篡改内核态 CPU 状态 / 直访内核内存 / 绕过安全入口）+ F2 黑名单（用户内存与 MMIO/PIO 只能经 privileged 安全代理，functions 不得触其内部模块）。**I6 的真实执法面 = privileged 侧 DMA safe API 的形状**（`src/kernel/privileged/dma_buf.rs` 的 `DmaStream`、`src/kernel/privileged/dma/engine.rs` 的 `alloc_coherent`：DMA 缓冲只能由这些入口分配，functions 拿不到可写入内核内存的 DMA 句柄）**+ F2 黑名单**。原不变式断言腿的 I6 检查以三个文本模式搜全仓，实测零命中（结构恒真，不构成执法），已随该腿整腿退役；本节六条不变式作为**设计自检清单**保留，不再宣称有逐条断言的审计腿。

> 违反任一不变式 = 重新设计（不允许补丁式补救）.

## 5. 硬规则（零容忍，违反即拒收）

| # | 规则 | 检查方式 |
|---|---|---|
| F1 | functions 层 0 unsafe | functions crate 根 `#![forbid(unsafe_code)]`（编译期硬执法，局部 `allow` 不能覆盖；块 / fn / impl / trait 四形全覆盖） |
| F2 | functions 禁止访问 privileged 内部模块 | `audit_functions_boundary.py` 黑名单 |
| F3 | 新增代码禁止引入模块间循环依赖 | `audit_coupling.py` |
| F4 | privileged 任何 unsafe 块必须配 `// SAFETY:` 注释 | 块 / impl 由 clippy `undocumented_unsafe_blocks` 检测（三树 clippy 腿 + 2b feature 维均显式 `-D`，硬执法）+ `audit_safety_debt.py` 硬零对账（full 档，侧车已空 ⇒ 新增即红）；fn / trait 由 `missing_safety_doc`（`-D warnings` 已硬执法）；`unsafe extern` / 引用面由 `audit_safety_coverage.py` 判 100%（分工见 §2.2） |
| F5 | 双架构编译 0 warning 0 error | `./ci/build.sh all` |
| F6 | 核心审计全部通过 | 见 §2.2 |
| F7 | 中文注释强制 | `audit_comment_language.py` 0 violations |
| F8 | 公共 API 中文文档注释 | **存在性**由 rustc `missing_docs` 作准：已清零模块写 `#![deny(missing_docs)]`（门槛 1/2 硬执法），存量由 `audit_missing_docs_debt.py` 棘轮拦新增；**中文语言面**由 `audit_public_api_docs.py` 判 |
| F9 | 禁止死代码抑制与审计逃逸标注：`dead_code` / `unused*` 族**零容忍无豁免**；clippy 与一般 rustc lint 抑制只允许侧车已登记的存量；构建参数不得关掉上述 lint。**禁用清单见本节末 F9 专条** | `audit_dead_code_comment.py`（源码属性 + 构建参数双路）+ rustc `dead_code` lint |

**F9 禁用清单（零容忍；新增一律拒收，存量按侧车逐项冻结）**

| 类别 | 禁用形态 | 判定 |
|---|---|---|
| 死代码族 | `#[allow(dead_code)]` / `#[allow(unused…)]` / `#[expect(同族)]` / crate 级 `#![allow(unused…)]` | 硬零（0 处） |
| 抑制包裹 | 用 `#[cfg_attr(<任意条件>, allow(dead_code / unused…))]` 或宏、属性间接包出上述形态 | 同死代码族，硬零 |
| 审计豁免标签 | 任何 `#[allow(missing_docs)]` / `#[expect(missing_docs)]`（`doc` 族同义） | 禁止（`audit_missing_docs_debt.py` 内置检查） |
| 构建参数 | `-A dead_code` / `-A unused*` / `--cap-lints allow`，扫描面 = `ci/`、`scripts/`、`Makefile*`、`.cargo/config.toml`（仅 `ci/`+`scripts/` 下的 `.sh` / `.py` / `.mk` / `.toml` 与无扩展名脚本） | 硬零（0 处） |
| clippy 与一般 rustc lint | `#[allow(clippy::…)]` / `#[expect(clippy::…)]` / `#[allow(<rustc lint>)]` | 只允许侧车已登记形态；新增即红 |

- **本文不抄录数量**：权威读数 = `scripts/audit_dead_code_comment.baseline.json` 的 `totals`（机器派生，`--update-baseline` 为唯一写者）；本文只定义口径，避免与侧车双写漂移。
- **消除方式**：实现使用路径（让 `#[cfg]` 真正编译到）/ 移入测试模块 / 用实现消解常量 —— **不是**再加一层标注；也**不是**扩大基线。
- **侧车收缩**：清理抑制时用 `--update-baseline` 收缩快照并与源改动同批提交；某族清零后由脚本转硬零，不再进基线。

> **编码规范（建议性）**: 见 `docs/explain/spec-engineering.md`. 软规范非拒收条款.

## 6. 文档规范说明

- **`docs/plan/`**（任务规划）：强制使用结构化格式 — 每条目 = `描述：` + `方案：` + `状态：[]/[X]` + 可选 `详情：`
- **`docs/design/`**（目标架构设计）：存放子系统的**设计立场文档**（`*-design.md`），讲"子系统要演化成什么样、为什么这么选"——介于 plan/（可执行任务）与 explain/（现状说明）之间的长期设计主张（理论根基、业界取舍、开放议题）。**禁用**结构化字段与状态标记；采用与 explain 一致的自由描述风格。时态指向未来但每条主张锚定设计立场；可执行分解归 plan/，落地后稳定内容迁入 explain/、设计文档本体保留不删
- **`docs/explain/`**（描述性说明）：**禁用**结构化字段；采用 H1/H2 + 自然段落 + 表格 + 代码片段 + 列表的自由描述风格
- **`docs/report/`**（生命周期内的结果报告：诊断/审计/评估/测试/性能等）：用途是作为**制定 plan 与启动修复工程的输入依据**；内容描述规则与 explain 一致（自由描述风格，禁结构化字段与状态标记）；定位为"某次执行结果的一次性快照"。**报告正文只读**：需要修订时，须先向用户申请授权；获得授权后以"追加修订记录"或在 `docs/report/` 新开文档的形式落地，不得改动既有正文. 历史 audit-* 仍在 `docs/plan/` 原位保留, 新报告写 `docs/report/`
- **`docs/plan/archive/`**：保留所有历史格式（含日期），作为历史快照不再修改

**代码同步范围（源码路径新鲜度）**：只有 `docs/explain/`、`docs/design/` 与根文档（`AGENTS.md` / `README.md` / `README.en.md` / `docs/README.md`）**必须与代码同步**——它们描述当前形态，其中的源码路径失效即文档失真。`docs/plan/`（含 `archive/`）条目记录的是**执行当时**的代码形态（批次目标文件、实测行数、已下沉或删除的模块），`docs/report/` 正文只读（见 §6），三者**不要求路径新鲜**：把它们计入漂移等于要求文档篡改历史记录。§9.2 要求 plan 同步的是状态标记 `[]/[X]`，不是历史路径文本。此范围由 `tools/check_doc_paths.py` 实现，已接入 `ci/audit.sh` `full` 档步骤 2g 阻断腿（校验反引号与 markdown 链接两形态源码引用；设计册计划新建路径按 git 全历史零命中免报）。

**核心原则**: 文档状态由 git 提交历史承载（`git log -- <path>` / `git blame`），不在文档内写日期；文件名不带日期前缀.

## 7. Git 规范

### 7.1 Commit 规范

- **主题行**：命令式，≤ 72 字符.
- **常见前缀**：`Fix` / `Add` / `Remove` / `Refactor` / `Rename` / `Implement` / `Enable` / `Clean up` / `Bump` / `docs` / `test` / `build` / `chore`.
- **Scope 标识**：`feat(net): W4.2.3 socket_open_stub Tcp/Udp 实装`

### 7.2 PR 规范

- 一个 PR 一个主题. CI 必须全部通过.
- TCB 占比上升需在 PR 描述中说明原因与后续降低计划.
- 新增 privileged unsafe 块需 review 多名 reviewer.

### 7.3 Remote 操作约定

> **本节是远程 Git 操作（`push` / `pull` / `fetch` / `clone`）的前置规范**.

进行任何远程 Git 操作前，**必须**先查询当前 git 状态信息，遵循用户的实际配置（不预设约定）：

- **查询当前 remote 配置**：`git remote -v` 查看远程仓库 URL 与命名
- **查询当前分支与上游**：`git branch -vv` + `git status` 查看本地分支与远程跟踪
- **查询远程默认分支**：`git symbolic-ref refs/remotes/origin/HEAD`（如果配置）或 `git remote show <remote>`
- **查询未推送提交**：`git log --oneline @{u}..` 查看 ahead 数

**遵循用户喜好**：

- AI **不预设** remote 命名约定（如"必须叫 `origin`"），不预设推送策略（如"必须 rebase"），不预设分支命名（如"必须叫 `main`"）
- 根据查询结果，**复用用户当前的命名与配置**
- 若用户未配置某项，**提问**而非假设（见 §11.1）

**禁止行为**：

- 在未查询状态下硬编码 `origin` / `main` / `git push` / `git pull --rebase` 等命令
- 假设远程默认分支是 `main`（可能是 `master` / `develop` 等）
- 假设 remote 名称（可能是 `origin` / `upstream` / 其他）

**常设授权（用户 2026-12-10 授予）**：本项目 `main` 的常规提交**无需逐次征询**即可推送。授权范围仅限"已通过 §2.3 七门槛、提交信息用中文 `type(scope): 描述`、`main` 与上游保持 fast-forward"的普通推送；以下操作仍须用户明确同意：`--force` / `--force-with-lease` 等历史重写、`--no-verify` 绕过 pre-push 门禁、删除或改写远端分支与标签、修改 remote 配置。前置状态查询（本节前四条）与门禁失败的如实报告义务不因授权而免除。

**push 触发 pre-push 门禁（预期行为）**：`git push` 会先执行 `scripts/git-hooks/pre-push` 的双架构构建门禁（详见 §2.1），耗时增加属正常；被拒绝时按 hook 输出读 `other/build/log/prepush_*.log` 定位，**不得**以 `--no-verify` 绕过了事（绕过须用户知情同意）。

**示例**（流程而非命令模板）：

```
1. 查询: git remote -v → 确认 remote 名 + URL
2. 查询: git branch -vv → 确认当前分支 + 上游
3. 查询: git status → 确认 working tree 干净 + ahead/behind
4. 提问: 推送策略 (rebase / merge / fast-forward) 与目标分支
5. 执行: 用户确认后, 按用户实际配置执行 git push
```

## 8. 测试规范

- **每个 bug 修复加回归测试**（附 issue 引用）.
- **测用户可见行为**（公共 API），不测内部实现.
- 修改跨模块接口必须补充集成测试（host-tests）.
- 公共 API 必须有单元测试（no_std 单元 + host-tests 集成）.
- **非 happy path 覆盖**：新增 / 修改公共 API 的测试至少覆盖一个失败形态 —— 零长 / NULL、越界与带长度字段的加法回绕、**值-结果参数的容量小于实际长度（截断）**、错误分支或并发面；只有成功路径的测试不构成完成.
- **回归测试可证伪**：bug 修复的复现测试须在缺陷存在时（或注入缺陷后）真红，修复后真绿；提交说明记录该负控制读数. 仅"修复后通过"不作为回归证据.
- **性能指标**是一条**测试腿**，不是一个相对阈值门禁：每项一个绝对预算 `budget_ns_per_op`（`host-tests/benches/baseline.json`，由 `scripts/record_bench_baseline.py` 按「k 次采样中位 × 10 向上取整到两位有效数字」与读数同批钉下），判定在 `host-tests/tests/perf_metric_test.rs`（release 实测 vs 预算，基线缺条目与条目已消失双向判红），由 `make -f Makefile.ci ci-bench` 与 `bash ci/audit.sh full` 步骤 2f 执行。**不**要求每次 PR 更新读数；算法改进 / 依赖或工具链升级后用 `make -f Makefile.ci ci-bench-record`（每项 5 次取中位）重录，预算随本次中位重算。**不**再用「与单份基线比 15%」的相对判据——宿主抖动（短测量窗条目 5 次采样摆幅可达 1.43 倍）会被读成回归.

## 9. 预存问题处理

### 9.1 决策灰色地带

遇到方案 A vs B 选择时，AI 应停下询问用户而非自行选择（属"决策者"职责）。**绝不盲从 Linux 实现**（§11.1 强调）。

### 9.2 文档与代码不同步

当代码实装完成但 plan 文档状态仍标 `[]` 或未更新时，视为预存问题，立即同步. 流程：grep + git log + 改为 `[X]` + 重跑 §2.3 验证门槛.

### 9.3 死代码零容忍

新增代码和预存代码一律禁止任何类型的死代码注释（`#[allow(dead_code)]` 等），无豁免. 硬件规范常量必须通过实现使用路径消除. 见 §5 F9.

## 10. 源码调研要求（强制流程）

> **本节是实施前的强制流程规则**. 与 §11.1 编码前先思考联动: 先思考, 再调研, 再规划, 再施工.

### 10.1 调研范围

开始实施用户指派的工程前，**必须**调研与工程相关的源码，构成清晰的源码认知后再规划施工.

调研范围（按工程相关性排序）：

- **直接相关模块**：当前工程要修改/扩展的源文件、所在目录、相邻模块
- **依赖模块**：被调用方、被调用方所在子树（privileged / functions）的公开 API
- **约束相关**：安全不变式（§4.2 I1-I6）、硬规则（§5 F1-F9）、编码规范（`docs/explain/spec-engineering.md`）
- **相似工程**：git log 中同类工程的历史实现（`git log --oneline -- <related_path>`）
- **设计文档**：`docs/explain/` 下相关章节，确认当前设计意图

### 10.2 认知构建要求

调研应**形成可追溯的源码认知**，而非简单浏览：

- 用 `grep` / `glob` / `read` 工具系统性搜索（不是随手 cat）
- 跟踪关键类型/函数/常量的**定义位置与所有使用点**
- 理解模块间的**调用关系与依赖方向**
- 识别**潜在冲突点**（与现有规范/规则/约束的兼容性）
- 对不清楚的地方**提问**（见 §11.1），不假装理解

### 10.3 规划与施工

源码认知构成后，**再**进入规划与施工：

- **规划**：基于认知编写简要计划（步骤 + 验证项，见 §11.4）
- **施工**：遵循 §11.2 外科手术式修改原则
- **同步**：文档与代码同步（见 §9.2）

### 10.4 跳过调研的后果

- 跳过调研直接施工 → **高概率引入 §6 硬规则违反**（F1/F2/F4 等）
- 跳过调研导致设计冲突 → 重做成本远大于调研成本
- 跳过调研做出错误假设 → 违反 §11.1"不要假设"准则

**质量保证**: 源码调研是工程质量的**前置门槛**，不是可选步骤.

## 11. AI 行为准则

> Edgine 项目的 **LLM 通用行为准则**. 与上述项目规则协同使用. 冲突时 **以前述项目规则为准**.

### 11.1 编码前先思考

**不要假设. 不要掩饰困惑. 明确呈现权衡.**

在实现之前：
- 明确写出你的假设. 如果不确定，就提问.
- 如果存在多种解释，先把它们列出来，不要默默自行选择.
- **决策灰色地带**（方案 A vs B 选择）：停下询问用户，不擅自选择. 见 §9.1.
- **实现路径选择（简约 vs 相对完整）**：用户委派的工程若涉及架构关键路径（调度器/同步原语/安全敏感模块/TCB 边界），或工程复杂度本身具有二义性（"最小 demo 还是工业级实装"），AI **必须先向用户提问** 二选一（简约实现 / 设计相对完整的实现），获得明确授权后再施工.见 §11.3.
- **实施前必须先做源码调研**（§10），构建清晰认知后再规划施工.

#### 11.1.1 长远视角

分析当前方案是否为内核长期演进的最优解，而非仅满足当下需求的最短路径.

#### 11.1.2 业界参考

同类问题参考其他内核（Linux / Redox / seL4 / Asterinas / Genode 等）的处理方式，吸纳其经过验证的设计优点，结合 Edgine 自身的架构约束独立推理. 目标有二：一是避免重复踩坑、少走弯路；二是在充分理解业界取舍本质后，探索出优于现有业界实现的新方案.

### 11.2 外科手术式修改

**只改必须改的内容. 只清理你自己造成的问题.**

编辑现有代码时：
- 不要"顺手优化"相邻代码、注释或格式.
- 不要重构没有坏掉的部分.
- 保持现有风格，即使你个人会写成别的样子.
- **如果发现无关的预存问题**：可以指出，但 **不要顺手删除**. 报告给用户，等待单开 PR 或明确授权.

检验标准：每一行改动都应当能直接追溯到用户请求.

### 11.3 简约实现为默认 + 显式询问前置

**默认路径：在保证质量的前提下采用简约实现.任何超出最小可行解的复杂度都需在代码中以 SIMPLIFIED 注释标记, 以便后续审查时识别简化意图与扩展边界.**

- **简约实现细则**（与 docs/explain/spec-engineering.md 一致）：
- 不为单次使用的代码创建抽象、不为"将来可能用到"预留扩展点.
- 不加入超出当前需求范围的功能、可配置性、灵活性.
- 三行重复代码优于一个过早抽象；自问"一个资深工程师会认为这太复杂了吗？".
- 如果你写了 200 行，但 50 行就够，就重写.
- **SIMPLIFIED 注释标记**（必填，简约实现路径专属）：
- 格式：`// SIMPLIFIED: <具体简化点>; <影响面>; <何时需扩展>`
- 位置：直接放在被简化代码的上方（函数体 / 结构体 / trait impl / 模块顶部均可）.
- 触发场景：跳过错误处理路径 / 合并分支 / 硬编码魔法数 / 省略 trait 抽象 / 简化为 if-else 而非 match / 复用其他模块内部接口 / 暂用全局可变替代局部状态 等.
- 反例：仅写 `// 简化实现` 或 `// TODO 完善` 不合格 — 必须说明"简化了什么 + 影响 + 何时需扩展".
- **关键例外（必须前置询问）**：
- 用户委派的工程若涉及**架构关键路径**（调度器 / 同步原语 / 安全敏感模块 / TCB 边界）或**工程复杂度本身具有二义性**（如"最小 demo 还是工业级实装"），AI **不得自行选择实现路径**，必须先通过 AskUserQuestion 给出方案对比（复杂度估算 / 验证成本 / 后续扩展难度），由用户显式授权后再施工.
- 提问模板：列方案 A（简约）+ 方案 B（相对完整）+ 推荐项 + 各自取舍（行数估算 / 测试覆盖 / 后续扩展成本 / 与 §2.3 验证门槛的契合度）.
- **「相对完整」的本项目定义**：指 **代码逻辑稳定且相对可靠完备** — 即路径 / 边界 / 错误分支完整闭合、具备单元测试覆盖、可长期稳定运行；**不**追求"工业级功能最全"或"对齐 Linux 全部语义".
- **禁止"事后自圆其说"**：已按 A 方案施工后才发现"应该选 B"，必须登记为预存问题（§9.2），不擅自追加范围.

**判断口诀**：
- 用户委派的是**实验 / 原型 / 验证工程** → 默认 A（简约），**无需询问**（除非是核心子系统关键决策）.
- 用户委派的是**生产 / 架构 / 长期演进工程** → 即使默认选 A 也**必须询问**（用户可显式说"用 A 即可"跳过）.
- 不确定时 → 询问（§11.1 决策灰色地带原则）.

### 11.4 目标驱动执行

**先定义成功标准，再循环推进，直到验证通过.**

把任务转换成可验证的目标：
- "添加校验" → "先为非法输入写测试，再让测试通过"
- "修复这个 bug" → "先写能复现它的测试，再让测试通过"
- "重构 X" → "确保改动前后测试都通过"

具体的项目验证门槛见 §2.3. 任何一项失败 → 本轮未完成.

**成功标准强度与 §11.3 实现路径联动**：成功标准的强度由 §11.3 选定的路径（简约 vs 相对完整）决定 — 简约路径下成功标准可以是"功能 demo + 核心测试通过"；相对完整路径下需加压"性能基准 + 全 syscall 兼容"等. 但 **§2.3 的验证门槛是底线, 任何路径都不可豁免**（门槛清单与条数只在 §2.3 持有, 本文其余处不复制, P-70 甲 单源化）.

### 11.5 工程外问题代码处置

执行当前工程任务时，若发现与本次工程无关的问题代码，通过提问工具向用户确认处置方式（**规划方案并修复** / **记录到 docs/plan/** / **搁置与跳过**）. 禁止在用户未确认前自行处置. 因本次工程改动直接导致的遗留项（§9.3 范畴）必须在本轮修复，不需询问.

### 11.6 AI 输出自审查清单

任何 AI 输出（代码/文档/脚本）在提交给用户前, AI 必须先对照本清单自审; 合并前再经用户终审：

- **架构合规**：未越过 §5 硬规则（F1-F9），未引入 functions unsafe
- **安全注释**：privileged `unsafe` 块都有 `// SAFETY:` 注释（F4）
- **决策溯源**：关键设计选择有对应 commit 消息或 plan 文档记录
- **测试覆盖**：新增代码有单元测试，跨模块接口有集成测试
- **文档同步**：API 改动对应 docs/explain 或 docs/plan 同步更新
- **不留 TODO**：无 `// TODO(TRACK-...)` 未处理项
- **风格一致**：命名/注释/格式符合 `docs/explain/spec-engineering.md`
- **不盲目重构**：未对用户未要求的部分做"顺手优化"（§11.2）

AI 输出若不通过上述自审清单，视为预存问题，必须修复后才能提交与合并.

---

**如果这些准则正在发挥作用，你会看到：** diff 中不必要的改动更少，因为过度复杂而返工的次数更少，而且澄清性问题会出现在实现之前，而不是出错之后.