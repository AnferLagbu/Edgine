#!/bin/bash
# Edgine 内核代码审计脚本
# 工具栈: cargo check (双架构) + clippy (pedantic: 内核双架构 + host-tests / src/user /
#         src/rust 壳 / edgine-abi 四树, 含 feature 维) + rustfmt
#         + audit_*.py 审计腿群 + Lockbud 死锁扫描 + QEMU 真实启动 (full 档)
# 用法: ./ci/audit.sh [quick|full]   (缺省档 = quick)
#       AUDIT_RELEASE=1 ./ci/audit.sh full   (发布证据模式: 任一腿零读数即失败;
#                                             smoltcp 腿另查上游时效性, 不可达即红)
#
# - quick: 步骤 0.5a–0.5n 审计腿群 + 1 双架构 check + 2/2b clippy (2 内核双架构 + 四树 pedantic
#           扩围, 2b feature 维) + 2c rustfmt, 到 2c 后即退出
# - full:  quick + 2d 内核测试 release 维 compile-only + 2e 存量审计腿群 (P-49) + 2f 性能指标测试腿 + 2g 文档路径/注释承诺/let _ 丢弃/注释路径/报告计划联动腿 + 3 Lockbud + 4 QEMU
#
# P-56 甲: 原「3 SAFETY 注释覆盖率统计」与「6 模块级 SAFETY 不变式」两条统计腿已删除 ——
# 前者与 0.5 组的 audit_safety_coverage.py 同名不同尺 (实测 131% 的「覆盖率」), 后者统计
# 注释文案出现频次且在删除前每次都稳定打黄字 (实测仅 1 个文件命中、阈值 >=5). 两者都不
# 承重, 只训练读者忽略黄字; 剩余步骤由此重编号 (Lockbud 4→3, QEMU 7→4).
#
# P-48 甲订正两处自述失真: 原工具栈行宣称含一个已于 2026-06-26 退役的 UB 检测工具 (退役
# 记录见下方退役注记, 那里是单源), 且原档位行把 quick 称作「CI 默认」—— 验收判据由 AGENTS
# §2.3 第 3 条定为 **full 全绿** (quick 不含 2d / Lockbud / QEMU, 不构成验收依据), 而远程
# 仅 Gitee、无流水线, 「CI 默认」本无对应物. 到位腿数**不写进本块**, 由 0.5n 腿单点断言,
# 免得这里成为第二个会漂移的计数源; 本块的出现过的工具名一律以实际腿为准.

set -euo pipefail

RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[1;33m'
BLUE='\033[0;34m'
NC='\033[0m'

PROJECT_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$PROJECT_ROOT"

MODE="${1:-quick}"

# R1-6 发布证据模式: 缺省保持开发机可用 (P-55 乙: 缺 QEMU 仍可跑其余腿, 只记账不阻断),
# 但发布证据不得把「未执行」读成「通过」. AUDIT_RELEASE=1 时任一腿零读数 ⇒ exit 1,
# 由 report_unexecuted_legs 在两个档位出口统一判定 (不另设第二张 skip 台账).
AUDIT_RELEASE="${AUDIT_RELEASE:-0}"

# 构建模式显式化 (方案 B): 裸机构建显式注入 build-std (src/rust/.cargo/config.toml
# 已删全局 [unstable] build-std). 避免 cwd 隐式加载 — src/rust 目录内 host-target
# 构建会触发 E0152 双 alloc 冲突 (DECISION-021 同族). 详见主计划文档 §10.
BUILD_STD_CFG=(--config 'unstable.build-std=["core","compiler_builtins","alloc"]' --config 'unstable.build-std-features=["compiler-builtins-mem"]')

step() { echo -e "\n${YELLOW}━━━ $1 ━━━${NC}"; }
ok()   { echo -e "${GREEN}✓ $1${NC}"; }
err()  { echo -e "${RED}✗ $1${NC}"; exit 1; }

# ── P-46 甲: 审计腿存在性包装的 fail-closed 出口 ─────────────────
# 本脚本用 `if command -v python3 && [ -f 脚本 ]` 包住 13 处审计腿, 且原先**全部没有
# else**; step 头又写在包装内部 ⇒ 条件为假时该腿连一行日志都不留, 退出码仍是 0
# (负控制实测: 把 audit_repr_c.py 改名 ⇒ quick 里 repr_c 出现 0 次且 EXIT=0).
# 即「audit 全绿」与「少跑了几条腿」在日志上不可区分. 现每处补 else 走本函数,
# 按用户裁定「缺 python3 与缺脚本一律硬失败」, 只在文案上区分成因.
# 与 0.5k2 (P-45 coupling 腿) 同形态, 后者是本修法在仓内已有的先例.
audit_leg_missing() {
    local leg_name="$1" leg_path="$2"
    if ! command -v python3 >/dev/null 2>&1; then
        err "审计腿未执行: ${leg_name} —— 环境无 python3 (fail-closed, 不接受假绿)"
    fi
    err "审计腿未执行: ${leg_name} —— ${leg_path} 不存在 (fail-closed, 不接受假绿)"
}

# ── P-46 乙: 到位清单单点断言 ──────────────────────────────────
# 甲把「静默消失」变成硬失败, 但 13 个维护点上新增第 14 条腿仍可能忘写 else.
# 故再加一道: 每条腿调起前 mark_leg 登记, 0.5n 处单点比对「期望清单 == 实际到位」.
# 期望清单是手写字面 ⇒ 由 host-tests 结构锁 `test_audit_sh_audit_legs_are_fail_closed`
# 与本清单互校 (AGENTS.md §2.2 的强制项必须逐项出现在此), 防它自身漂移.
# 18 项 = 17 条被存在性包装的腿 (含两个 for 循环各展开 3 条) + 0.5k2 的 coupling.
# (门禁健康度收敛 批4: invariants 与 once_cell 两腿整腿退役, 19 → 17;)
# (P-82 乙: features 腿本就在两档都跑, 但只在运行时 mark_leg, 没进本清单 ⇒ P-69 反向对账
#  认不出它, §2.2 一点名就红. 本轮补登记, 计数 17 → 18.)
# (PF-12b: mm_swap_points 是本清单里唯一「判源码形态而非运行行为」的腿 —— 它钉的是
#  `Process::mm` 写点全集, 因为跨进程 maps 的 UAF 窗口在功能测试里构造不出来. 18 → 19.)
AUDIT_REQUIRED_LEGS="features tcb_ratio unsafe block_registration c_naming comment_language tlb_receive_order aarch64_kernel_fp_free repr_c volatile_access static_mut functions_boundary safety_coverage deadlock_matrix coupling orphaned_init unwired_pub_fn dead_code_comment mm_swap_points"
# ── P-49: 仅 full 档执行的存量审计腿清单 ──────────────────────
# 六条脚本此前在仓内**零调用者** (P-49 测绘), §2.2 与 plan 里点名它们却没有任何本地执法
# 路径. 本轮接入 step 2e —— 位置在 quick 早退分支**之后** ⇒ 不进 AUDIT_REQUIRED_LEGS
# (0.5n 在两档都断言, 放进去会让 quick 恒红), 改由 2e 段的 full 档到位断言单点比对.
# 清单形态 = 「腿名:scripts/ 下相对路径」成对, 路径不套 audit_* 命名约定 (废弃命名腿那条实为
# scan_obsolete_naming.py, 自测那条在 tests/ 子目录), 由 host-tests 结构锁逐项核验真实存在.
# 第 7 条 implicit_deps_selftest 是 P-49 甲・自测锁的执行点 —— 一个只有人手工跑的自测
# 与"零调用者审计脚本"是同一个病灶, 接线时若不给它调用点, 本轮修法当场失效.
# 第 8 条 audit_selftest 是 P-50 ③ 的执行点, 同型但更隐蔽: 它的四个用例此前在自测文件里
# "手动模拟"检测算法 (检测器退化时自测照样全绿). 真调化后若仍只留在从不触发的
# 托管 CI workflow 里, 等于把 P-49 的病灶换个位置复现 (该目录已整目录退役, GitHub
# workflows 只覆盖七门槛的严格子集, 见 AGENTS §2.3).
# 第 9 条 missing_docs_debt 是 P-59 裁定 ① 的执行点: F8 的存在性由 rustc `missing_docs`
# 作准 (AGENTS §5 原写的 `clippy::missing_docs_in_crate_items` 是不存在的 lint 名, 故编译器
# 执法长期为零), 本腿取该口径读数与存量债册双向对账, 只拦新增不豁免存量 —— 每批补写完
# 就把该模块转 `#![deny(missing_docs)]` 硬执法 (清零工程 P-66).
# 第 10 条 vacuous_needle 是 2026-11-07 裁定「树级形态腿」的执行点: 反向针 (接收者被 `!`
# 否定的 contains/matches/find) 里出现纯正则记号即恒真 —— 正向针匹配不到当场红, 自带证明,
# 反向针永远绿, 在 CI 日志里与真判据不可区分. 病灶实测来自 lockdep A/B 合格线那条
# `$r_i.*$R_MAX` 针, 当时只是被 clippy 的 needless_raw_string_hashes 顺带撞见, 不是执法.
# 判白只有「针内含引号字符 ⇒ 被搜索的是逐字源码文本」一条内在规则, 不设人工豁免表;
# 曾考虑的「针文本在仓内别处逐字存在」已实测否决 —— 台账会原文引用被修掉的恒真针.
# 门禁健康度收敛 批4 名额置换: reverse_deps 整腿退役 —— P-71 crate 拆分后
# `crate::functions` 在 privileged crate 内不可解析, 该腿判据结构恒真 (退役前实测全仓
# 3 处命中全在注释里); 其两个 §7.3 分类器已迁入 audit_implicit_deps.py, 执法面无损失.
# 空出的名额接 safety_debt (批3 实装, D-5 乙): clippy `undocumented_unsafe_blocks`
# 检测器读数与存量侧车双向对账, 只拦新增; 存量清零后转硬执法 (批5a-5g).
# 第 11 条 safety_content (safety-comment-fidelity 册 C1 / ⑮ 甲): SAFETY 理由的
# **内容面** —— 债册只判「有没有、在不在正确位置」, 占位短语 (「调用方保证指针/类型
# 有效」等) 照样通过且不计入债册. 本腿纯文本扫描 `src/kernel` (排除 vendored smoltcp,
# 含 #[cfg(test)]), 按窄/宽两口径与机器派生侧车双向对账, 只拦新增.
AUDIT_REQUIRED_LEGS_FULL="implicit_deps:audit_implicit_deps.py implicit_deps_selftest:tests/audit_implicit_deps_selftest.py audit_selftest:tests/audit_selftest.py feature_semantics:audit_feature_semantics.py safety_debt:audit_safety_debt.py safety_content:audit_safety_content.py public_api_docs:audit_public_api_docs.py missing_docs_debt:audit_missing_docs_debt.py smoltcp_purity:audit_smoltcp_purity.py obsolete_naming:scan_obsolete_naming.py vacuous_needle:audit_vacuous_needle.py"
AUDIT_RUN_LEGS_FULL=""
mark_leg_full() { AUDIT_RUN_LEGS_FULL="${AUDIT_RUN_LEGS_FULL} $1"; }
AUDIT_RUN_LEGS=""
mark_leg() { AUDIT_RUN_LEGS="${AUDIT_RUN_LEGS} $1"; }

# ── P-69 乙: 腿清单与 AGENTS §2.2 反向对账 ──────────────────────
# 病灶 (P-59 负控制 C5a 实测): 两处到位断言的期望值与实测值同源于清单变量本身,
# 把整条腿从清单摘掉时 runtime 仍打「到位」全绿 (9/9 → 8/8), 只有 host-tests 会红.
# 本段把「文档说强制」作为外部期望: §2.2 里以反引号点名过的每个 audit_*/scan_* 脚本,
# 其腿名必须出现在两档清单之一 —— 文档有而清单无, 即摘腿 / 新增脚本未接线, 硬失败.
# 反向 (清单腿未在文档里点名) 不判: §2.2 自述「本表为常用核心门禁项, 非穷举」,
# 如 quick 档的 unsafe 腿映射 tools/audit_unsafe.py, 全量清单脚注才有它.
# 若 python3 缺失也走 else 分支硬失败, 与 13 条 python 审计腿的 fail-closed 同语义.
if python3 - "$PROJECT_ROOT/AGENTS.md" "$AUDIT_REQUIRED_LEGS" "$AUDIT_REQUIRED_LEGS_FULL" <<'PY'
import re
import sys
from pathlib import Path

doc_path, quick_line, full_line = sys.argv[1:4]
doc = Path(doc_path).read_text(encoding="utf-8")
sec = doc[doc.index("### 2.2"):doc.index("### 2.3")]

# §2.2 内反引号点名的审计脚本 (可带 .py): 含表格「脚本」列与两条脚注的腿清单.
declared = set(re.findall(r"`((?:audit|scan)_[a-z_]+)(?:\.py)?`", sec))
wired = {s.split(":", 1)[0] for s in (quick_line.split() + full_line.split())}


def leg_names(ident):
    # 腿名约定: 多数去掉 audit_ / scan_ 前缀即为腿名 (scan_obsolete_naming 对应
    # obsolete_naming), 少数保留全名 (audit_selftest 登记的就是 audit_selftest),
    # 故同时给出两个候选与清单求交.
    out = {ident}
    for prefix in ("audit_", "scan_"):
        if ident.startswith(prefix):
            out.add(ident[len(prefix):])
    return out


missing = sorted(i for i in declared if not leg_names(i) & wired)
if missing:
    for ident in missing:
        print(f"AGENTS §2.2 点名 {ident}, 但两档清单都没有对应腿", file=sys.stderr)
    sys.exit(1)
print(f"✓ {len(declared)} 条文档点名腿全部在册")
PY
then
    ok "P-69 腿清单与 AGENTS §2.2 反向对账: 通过 (文档点名腿无摘除)"
else
    err "P-69: §2.2 点名的审计腿不在两档清单里 —— 摘腿或未接线 (fail-closed, 不接受假绿)"
fi

# ── P-47 甲: 「本腿未执行」台账 ────────────────────────────────
# 外部工具型腿 (Lockbud) 在工具缺失时根本不产生读数, 原先这种状态与「工具发现了
# 问题」共用同一句不阻断黄字 ⇒ 「audit 全绿」里混进了「这条腿从未跑过」.
# 现拆两态并单列一张 skip 台账, 在 quick / full 两个出口都播报未执行腿数,
# 让「绿」不再能被读成「所有腿都给出过验证」.
# 只登记「腿已进入但因环境缺失而未执行」的腿; 档位本身不执行的 full-only 腿不在此列
# (那属 P-48 的 quick-vs-full 口径, 由 P-57 甲的 report_mode_boundary 在日志里播报).
AUDIT_SKIPPED_COUNT=0
AUDIT_SKIPPED_LEGS=""
skip_leg() {
    local leg_name="$1" leg_reason="$2"
    AUDIT_SKIPPED_COUNT=$(( AUDIT_SKIPPED_COUNT + 1 ))
    AUDIT_SKIPPED_LEGS="${AUDIT_SKIPPED_LEGS}  - ${leg_name}: ${leg_reason}"$'\n'
    echo -e "${YELLOW}⚠ ${leg_name} 本腿未执行: ${leg_reason}${NC}"
}

report_unexecuted_legs() {
    if [ "$AUDIT_SKIPPED_COUNT" -eq 0 ]; then
        ok "本轮因环境缺失未执行腿数: 0"
    else
        echo -e "${YELLOW}━━━ 本轮因环境缺失未执行腿数: ${AUDIT_SKIPPED_COUNT} —— 以下腿零读数, 不可当作已验证 ━━━${NC}"
        printf '%s' "$AUDIT_SKIPPED_LEGS"
    fi
    # R1-6: 发布证据模式下, 零读数腿不再只是黄字台账 —— 它必须改变退出码.
    if [ "$AUDIT_RELEASE" = "1" ]; then
        if [ "$AUDIT_SKIPPED_COUNT" -ne 0 ]; then
            err "发布证据模式: ${AUDIT_SKIPPED_COUNT} 条腿零读数 —— 不得计入通过 (R1-6)"
        fi
        ok "发布证据模式: 全部腿均有读数 (AUDIT_RELEASE=1)"
    fi
}

# ── P-57 甲: 档位覆盖边界进日志 ────────────────────────────────
# P-48 把 quick 的覆盖边界写进了头部自述与 AGENTS §2.3, 但日志收尾只播报 skip 台账;
# 旧收尾的「未执行腿数: 0」按 P-47 语义只代表「没有因环境缺失而中断的腿」, 不代表
# full-only 腿跑过 —— 只看日志的人会得到反向结论. 两个出口各播报一次档位与边界,
# 与 skip 台账各说各事; 结构锁 `test_p57_log_self_reports_mode_and_environment_ledger`
# 锁住 quick 行必须点名 full 与不含的步骤.
# 条件里用 ${MODE} 而非 $MODE: 三条既有结构锁按「MODE 等于 quick」的字面定位早退
# 分支, 在本函数里复写同一字面会让它们把函数定义误认成早退位置.
report_mode_boundary() {
    if [ "${MODE}" = "quick" ]; then
        echo -e "${BLUE}→ 档位: quick —— 覆盖步骤 0.5a–2c; 不含 2d/2e/2f/2g/Lockbud/QEMU; 不构成 §2.3 第 3 条验收依据, 验收请用 bash ci/audit.sh full${NC}"
    else
        echo -e "${BLUE}→ 档位: full —— 覆盖步骤 0.5a–4 全部腿 (含 2d/2e/2f/2g/Lockbud/QEMU)${NC}"
    fi
    # smoltcp 纯度腿的档位边界 (读数不缩水的前提: 边界写在播报里, 而不是藏在脚本注释里)
    if [ "$AUDIT_RELEASE" = "1" ]; then
        echo -e "${BLUE}→ smoltcp 纯度: 本地逐文件清单 + 上游时效性 (.crate cksum, 不可达即红)${NC}"
    else
        echo -e "${BLUE}→ smoltcp 纯度: 本地逐文件清单 (零网络); 上游时效性未查 —— 发布证据请用 AUDIT_RELEASE=1${NC}"
    fi
}

# ── 0.5a 产物目录卫生门禁 ────────────────────────────────────────
# 临时/构建产物统一收敛到 other/ 下 (整个 other/ 被 .gitignore 覆盖).
# fail-closed: 若已跟踪文件中混入被忽略产物 (git ls-files -i -c --exclude-standard
# 非空), 说明产物被误提交 (历史上 .arch/target 等曾漏出), 阻断 CI 并提示移除.
step "0.5a/6 产物目录卫生 (tracked ∩ ignored = ∅)"
STALE_TRACKED=$(git ls-files -i -c --exclude-standard)
if [ -z "$STALE_TRACKED" ]; then
    ok "产物目录卫生: 无被跟踪的忽略产物 (全部收敛到 other/)"
else
    echo "$STALE_TRACKED" | head -20
    err "有被跟踪的忽略产物混入仓库 (见上), 需从 git 移除 (git rm --cached <path>)"
fi

# ── 0.5b TCB 度量报告 (E10) ──────────────────────────────────────
if command -v python3 >/dev/null 2>&1 && [ -f "$PROJECT_ROOT/scripts/audit_tcb_ratio.py" ]; then
    mark_leg "tcb_ratio"
    step "0.5b/6 TCB 度量报告 (E10)"
    "$PROJECT_ROOT/scripts/audit_tcb_ratio.py" 2>&1 | tail -20
else
    audit_leg_missing "tcb_ratio" "$PROJECT_ROOT/scripts/audit_tcb_ratio.py"
fi

# ── 0.5c. 构建期开关总账对账 (G2.5) ──────────────────────────────
# 纯文本解析, 秒级, 不编译; 位置在 quick 早退之前 ⇒ quick 与 full 两档都判.
# 四类不一致都红: 未登记 / 陈旧条目 / default 集合漂移 / 测试开关进默认面.
# 位置必须在 0.5n 的腿到位断言**之前**: 本腿要出现在 AUDIT_REQUIRED_LEGS 里
# 受「到位」断言保护 (P-82 乙 补登记时先漏了这一条, 断言当场指出 features 未到位).
if command -v python3 >/dev/null 2>&1 && [ -f "$PROJECT_ROOT/scripts/audit_features.py" ]; then
    mark_leg "features"
    step "0.5c/6 构建期开关总账 (config/features.toml 双向对账)"
    if "$PROJECT_ROOT/scripts/audit_features.py" 2>&1 | tail -8; then
        ok "开关总账: 清单与三个 Cargo.toml 一致, 无测试开关进默认面"
    else
        err "开关总账不一致! 见上方输出 (scripts/audit_features.py)"
    fi
else
    audit_leg_missing "features" "$PROJECT_ROOT/scripts/audit_features.py"
fi

# privileged 全量 SAFETY 注释覆盖审计
# quick 模式也会跑 (核心 fail-fast 门禁, 不需要 Lockbud 等 full 档重工具)
# B01-27 修复: audit_unsafe.py 窗口逻辑缺陷 (属性闭合行/多行属性误报) 已修复,
# 原 127 处"缺失"中 108 处实为工具误报 (已有 SAFETY 注释但未识别),
# 真实缺失 20 处已全部补齐, 基线归零 (0 容忍, 任何缺失即 CI 失败).
EXPECTED_MAX_SAFETY_MISSING=0
if command -v python3 >/dev/null 2>&1 && [ -f "$PROJECT_ROOT/tools/audit_unsafe.py" ]; then
    mark_leg "unsafe"
    step "0.5/6 Privileged SAFETY 注释全量审计 (B01-27 工具修复, 基线 ≤${EXPECTED_MAX_SAFETY_MISSING})"
    AUDIT_RESULT=$("$PROJECT_ROOT/tools/audit_unsafe.py" --summary 2>&1 || true)
    echo "$AUDIT_RESULT" | tail -25
    MISSING=$(echo "$AUDIT_RESULT" | grep -E "缺 SAFETY:" | head -1 | awk '{print $NF}')
    # B01-16 修复: 当脚本输出为空或缺 "缺 SAFETY:" 行时, 视为异常 (fail-closed).
    # 原脚本静默通过 (无 ok 也无 err) 隐藏门禁失效.
    if [ -z "$AUDIT_RESULT" ]; then
        err "audit_unsafe.py 输出为空 (脚本异常或 privileged/ 为空)"
    elif [ -n "$MISSING" ] && [ "$MISSING" -le "$EXPECTED_MAX_SAFETY_MISSING" ]; then
        ok "privileged SAFETY 覆盖 (缺漏 $MISSING ≤ ${EXPECTED_MAX_SAFETY_MISSING} 基线)"
    elif [ -n "$MISSING" ] && [ "$MISSING" -gt "$EXPECTED_MAX_SAFETY_MISSING" ]; then
        err "privileged SAFETY 缺漏 $MISSING > 基线 ${EXPECTED_MAX_SAFETY_MISSING}, 需审查"
    else
        # 输出非空但未匹配 "缺 SAFETY:" 行 — 视为脚本异常
        err "audit_unsafe.py 输出格式异常 (未找到 缺 SAFETY: 行)"
    fi
else
    audit_leg_missing "unsafe" "$PROJECT_ROOT/tools/audit_unsafe.py"
fi

# I-43: 块设备抽象统一性 audit — 防驱动绕过 proto_block 桥接
if command -v python3 >/dev/null 2>&1 && [ -f "$PROJECT_ROOT/scripts/audit_block_registration.py" ]; then
    mark_leg "block_registration"
    step "0.5d/6 块设备单一桥接入口 (I-43)"
    if "$PROJECT_ROOT/scripts/audit_block_registration.py" 2>&1 | tail -10; then
        ok "I-43: 块设备驱动统一通过 proto_block::register_block_device"
    else
        err "I-43: 有块设备驱动绕过 proto_block 桥接! 见上方输出"
    fi
else
    audit_leg_missing "block_registration" "$PROJECT_ROOT/scripts/audit_block_registration.py"
fi

# I-07: C 风格命名残留 audit — 防 C 类型后缀/C 函数名混入 Rust 代码
if command -v python3 >/dev/null 2>&1 && [ -f "$PROJECT_ROOT/scripts/audit_c_naming.py" ]; then
    mark_leg "c_naming"
    step "0.5f/6 C 风格命名残留 (I-07)"
    if "$PROJECT_ROOT/scripts/audit_c_naming.py" 2>&1 | tail -8; then
        ok "I-07: 0 C 风格类型后缀, kmalloc/kfree 仅限 extern \"C\""
    else
        err "I-07: 有 C 风格命名残留! 见上方输出"
    fi
else
    audit_leg_missing "c_naming" "$PROJECT_ROOT/scripts/audit_c_naming.py"
fi

# TD-22: 注释语言一致性 audit — 硬阈值门禁 (违规 > 0 即 CI 失败)
# 已完成全部清理: 1983→0 (2026-06-15). 新代码引入英文段落注释将被阻断.
if command -v python3 >/dev/null 2>&1 && [ -f "$PROJECT_ROOT/scripts/audit_comment_language.py" ]; then
    mark_leg "comment_language"
    step "0.5g/6 注释语言一致性 (TD-22, 硬阈值)"
    AUDIT_OUT=$("$PROJECT_ROOT/scripts/audit_comment_language.py" 2>&1 || true)
    if echo "$AUDIT_OUT" | grep -q "PASSED"; then
        ok "TD-22: 注释中文化 100% 完成 (0 违规)"
    else
        VIOLATION_COUNT=$(echo "$AUDIT_OUT" | grep -E "FAILED:" | head -1 | awk '{print $5}')
        FILE_COUNT=$(echo "$AUDIT_OUT" | grep -E "FAILED:" | head -1 | awk '{print $NF}' | tr -d '()')
        err "TD-22: 英文段落注释残留 ${VIOLATION_COUNT} 处, 涉及 ${FILE_COUNT} 文件 (硬阈值, 阻断 CI)"
    fi
else
    audit_leg_missing "comment_language" "$PROJECT_ROOT/scripts/audit_comment_language.py"
fi

# S-14: TLB 失效接收侧三段次序 audit — 防"先 flush 后读代"的假追平
# (结构性次序问题, 运行期不可观测; 以静态 fail-closed 审计确定性覆盖,
#  见 docs/plan/archive/tlb-shootdown-epoch.md §5 注入 2)
if command -v python3 >/dev/null 2>&1 && [ -f "$PROJECT_ROOT/scripts/audit_tlb_receive_order.py" ]; then
    mark_leg "tlb_receive_order"
    step "0.5h/6 TLB 失效接收侧三段次序 (S-14)"
    if "$PROJECT_ROOT/scripts/audit_tlb_receive_order.py" 2>&1 | tail -8; then
        ok "S-14: 接收侧次序正确 (读代 → 全量失效 → 声明追平)"
    else
        err "S-14: 接收侧三段次序被破坏 (假追平风险)! 见上方输出"
    fi
else
    audit_leg_missing "tlb_receive_order" "$PROJECT_ROOT/scripts/audit_tlb_receive_order.py"
fi

# FP-06: aarch64 内核「零 FP/SIMD」反汇编白名单审计 — 防 EL1 出现浮点/NEON
# (软浮点 target 只保证编译期不生成 FP 指令, 无法拦截源码/汇编层的回退;
#  以反汇编白名单确定性覆盖, 见 docs/plan/archive/aarch64-kernel-fp-free.md FP-06)
# 产物: other/build/aarch64/kernel.bin —— 内核产物已按架构分目录 (P-10), 与 x86_64
# 不共用输出路径, 因此本步骤不再要求"先跑 build.sh aarch64": ./ci/build.sh all 现
# 已两架构各自链接, 两种产物同时存在. 旧共用路径曾使本审计在 build all 之后必读到
# x86_64 镜像而 fail-closed (假阳性, 非真实 FP 回退).
if command -v python3 >/dev/null 2>&1 && [ -f "$PROJECT_ROOT/scripts/audit_aarch64_kernel_fp_free.py" ]; then
    mark_leg "aarch64_kernel_fp_free"
    step "0.5i/6 aarch64 内核零 FP/SIMD (FP-06)"
    FP_AUDIT_OUT=$("$PROJECT_ROOT/scripts/audit_aarch64_kernel_fp_free.py" 2>&1) && FP_AUDIT_RC=0 || FP_AUDIT_RC=$?
    echo "$FP_AUDIT_OUT" | tail -20
    if [ "$FP_AUDIT_RC" -eq 0 ]; then
        ok "FP-06: aarch64 内核白名单外 FP/SIMD = 0"
    else
        err "FP-06: aarch64 内核存在白名单外 FP/SIMD 或不可检查 (fail-closed)! 见上方输出"
    fi
else
    audit_leg_missing "aarch64_kernel_fp_free" "$PROJECT_ROOT/scripts/audit_aarch64_kernel_fp_free.py"
fi

# ── 0.5j 内存安全静态防线 audit (repr(C) / volatile / static mut) ──
# 对应 I2/I5/I6 不变式与 LTO 字段错位防线; 源码级 fail-closed 确定性覆盖.
# 接线说明: 此前三脚本仅本地可跑、未接入 CI; 现纳入 quick 门禁 (见 AGENTS.md §2.2).
# P-61 乙 / A-4 丁: repr_c 与 volatile_access 均已转树级发现式 —— 前者要求多字段
# UnsafeCell/Cell/NonNull struct 带 #[repr(C)] (单字段偏移恒 0 豁免); 后者扫全树
# Cell/UnsafeCell 字段, 标量载荷必须走 read_volatile/write_volatile 或 addr_of!/as_ptr
# 地址形态 (单字段/泛型/原子/对象级载荷结构化豁免, 不设注册表与存量基线).
# static_mut 维持定点.
# 依赖 set -o pipefail 使 `cmd | tail` 管道正确反映脚本退出码 (B01-16 同源).
for MEMSAFETY_AUDIT in repr_c volatile_access static_mut; do
    if command -v python3 >/dev/null 2>&1 && [ -f "$PROJECT_ROOT/scripts/audit_${MEMSAFETY_AUDIT}.py" ]; then
        mark_leg "$MEMSAFETY_AUDIT"
        step "0.5j/6 内存安全防线 audit (${MEMSAFETY_AUDIT})"
        if "$PROJECT_ROOT/scripts/audit_${MEMSAFETY_AUDIT}.py" 2>&1 | tail -8; then
            ok "${MEMSAFETY_AUDIT}: 内存安全防线通过"
        else
            err "${MEMSAFETY_AUDIT}: 内存安全防线被破坏! 见上方输出"
        fi
    else
        audit_leg_missing "$MEMSAFETY_AUDIT" "$PROJECT_ROOT/scripts/audit_${MEMSAFETY_AUDIT}.py"
    fi
done

# ── 0.5k 硬规则 F1+F2 / F4 + 锁顺序专项核心审计 ────────────────
# 这三项在 AGENTS.md §2.2 里被列为「强制」门禁, 但此前只接入了 GitHub
# workflow (ci-lint.yml), 本地权威入口本脚本反而没跑 —— 本地绿而 CI 红 (或反之)
# 的根源. 现在归位: 本地一键门禁 = CI 同一判据, 且都是 fail-closed
# (三脚本均在违规时 exit 1 / exit 2).
# 调起方式 = `python3 脚本`: 三脚本在仓库里是 mode 644 (不可执行), 而 workflow
# 也正是 `python3 scripts/...` 调起 —— 直接执行会因权限不够而假失败,
# 依赖可执行位也不能保证跨 checkout 稳定 (与 workflow 保持同一调起形式).
for HARD_RULE_AUDIT in functions_boundary safety_coverage deadlock_matrix; do
    if command -v python3 >/dev/null 2>&1 && [ -f "$PROJECT_ROOT/scripts/audit_${HARD_RULE_AUDIT}.py" ]; then
        mark_leg "$HARD_RULE_AUDIT"
        step "0.5k/6 硬规则核心 audit (${HARD_RULE_AUDIT})"
        if python3 "$PROJECT_ROOT/scripts/audit_${HARD_RULE_AUDIT}.py" 2>&1 | tail -10; then
            ok "${HARD_RULE_AUDIT}: 硬规则门禁通过"
        else
            err "${HARD_RULE_AUDIT}: 硬规则被破坏 (F1/F2/F4 或锁顺序专项)! 见上方输出"
        fi
    else
        audit_leg_missing "$HARD_RULE_AUDIT" "$PROJECT_ROOT/scripts/audit_${HARD_RULE_AUDIT}.py"
    fi
done

# ── 0.5k2 硬规则 F3 模块耦合审计 (P-45 接线) ────────────────────
# AGENTS.md §5 F3 的「检查方式」一栏写的就是 audit_coupling.py, §2.2 还把它的 CI
# 门禁列标为「强制」——但此前本脚本里它没有任何调用点, 仓内唯一一处在从不触发的
# GitHub workflow (P-37 结案事实: 本仓只有 Gitee remote, 无流水线配置). 即 F3 长期
# 处于「文档强制、无执法路径」状态. 本段把执法路径补上, 不改动脚本判据本身.
# 接线点刻意选在 quick 早退分支 **之前** ⇒ quick 与 full 两个档位都覆盖
# (脚本自测耗时 ≈0.8s, 不构成档位成本负担; 行号随本脚本改动位移, 定位请 grep 段名).
# 退出码取自脚本本身: 用 `OUT=$(cmd) && RC=0 || RC=$?` 形态 (与 0.5i 的 FP-06 腿同
# 写法), 不走管道 ⇒ 不依赖 pipefail, 也不会把退出码取自 tail/grep.
# 刻意**不加** `if command -v python3 && [ -f … ]` 存在性包装 (P-46 的 fail-open 族):
# 脚本缺失或 python3 不可用时本腿必须硬失败, 而不是静默跳过后仍 EXIT=0.
# 判据 (P-54 收口, 取代旧的「合计引用 > 20 才阻断」): (a) INTERNAL_PATTERNS 清单内
# 的跨子系统内部访问 (severity 恒 HIGH ⇒ 阻断); (b) privileged + functions 两层的禁止
# 循环依赖与机器派生基线 scripts/audit_coupling.baseline.json 双向对账 —— 新环、任一
# 方向计数增加、或快照过期都 exit 1. 存量 5 对环 (privileged 4 + functions 1) 冻结在
# 侧车里, 那是快照不是放行阈值.
# 边模型 (P-65 乙 / P-73 丙): 阻断面只取声明级 use / pub use (含跨行语句); 非 use 行的
# 限定路径由 P-73 丙 做成**只报告不阻断**的第二矩阵, 以 `[D 只报告]` 前缀随本腿输出,
# 不进基线也不影响退出码 —— 故过滤串同时放行该前缀, 避免只报告读数被误读为阻断环.
step "0.5k2/6 硬规则 F3 模块耦合审计 (coupling)"
mark_leg "coupling"
COUPLING_OUT=$(python3 "$PROJECT_ROOT/scripts/audit_coupling.py" 2>&1) && COUPLING_RC=0 || COUPLING_RC=$?
echo "$COUPLING_OUT" | grep -E '^ *⚠|^>>>|\[D 只报告\]' || true
if [ "$COUPLING_RC" -eq 0 ]; then
    ok "coupling: F3 门禁通过 (两层循环依赖与基线一致, 完整矩阵见脚本 [1]/[2] 段输出)"
else
    echo "$COUPLING_OUT" | tail -30
    err "coupling: F3 被破坏 (跨子系统内部访问, 或循环依赖与基线不符)! 见上方输出"
fi

# ── 0.5l P-8 初始化编排孤儿入口审计 ────────────────────────
# O1 门禁: `#[unsafe(no_mangle)]` + 初始化语义 + 全仓 0 调用者 + 体内嵌套 ≥2 项 init
# ⇒「孤儿编排入口」. scheduler_init 曾以该形态挂住 10 项子系统 init, 生产环境从未
# 执行; `audit_unwired_pub_fn.py` 显式豁免 no_mangle (FFI 边界), 本项是那个盲区.
# 先跑 --self-test: 检测逻辑退化会让门禁静默全绿, 脚本自身必须先自证.
# O2 (退化 FFI 包裹, 存量 11 项) 仅报告不阻塞 —— 登记见
# docs/plan/net-e2e-tcp-echo-flakiness.md §6 P-12.
if command -v python3 >/dev/null 2>&1 && [ -f "$PROJECT_ROOT/scripts/audit_orphaned_init.py" ]; then
    mark_leg "orphaned_init"
    step "0.5l/6 孤儿初始化编排入口 audit (P-8) — 自检"
    if python3 "$PROJECT_ROOT/scripts/audit_orphaned_init.py" --self-test 2>&1 | tail -6; then
        ok "orphaned_init: 检测器自检通过"
    else
        err "orphaned_init: 检测器退化, 门禁不可信 (见上方夹具用例)"
    fi
    step "0.5l/6 孤儿初始化编排入口 audit (P-8) — 全仓扫描"
    if python3 "$PROJECT_ROOT/scripts/audit_orphaned_init.py" 2>&1 | tail -20; then
        ok "orphaned_init: 无孤儿编排入口 (P-8 不变式成立)"
    else
        err "orphaned_init: 发现孤儿编排入口! 子系统初始化从未执行"
    fi
else
    audit_leg_missing "orphaned_init" "$PROJECT_ROOT/scripts/audit_orphaned_init.py"
fi

# ── 0.5m P-13 零引用 pub fn / 未接线 syscall 编号审计 ──────────
# R2 (CRITICAL): `syscall/types.rs` 声明的 SYS_*/EG_* 编号未被 dispatch 分发 ⇒
# 用户态拿到编号却得 ENOSYS, 属接口欺骗, 无条件阻断. R1 零引用 pub fn 由用户裁定
# **常开 `--strict` 阻断**: 脚本把「未分类 R1」并入 warn 聚合 (`warn =
# r1_unclassified + R3_unused_module`), 故 `--strict` 对 HIGH>0 确实退 1. 门禁
# 强度与 §5 F9「零死代码无豁免」同构 —— 本轮 `apic::get_deadline` (本轮自身新增的
# 零消费者 API) 是靠下一轮审计才发现的, 常开后这类自伤在提交前即被拦.
# 前置事实: 存量 R1 已逐项甄别完毕 (未分类 HIGH 45 → 0, 其中 25 项经独立 oracle
# 对跑证实为工具假阳性, 19 项预存已分组登记) ⇒ 开启零摩擦. 台账见
# docs/plan/syscall-followup.md B-6, 过程记录见 net-e2e-tcp-echo-flakiness.md §6 P-13.
# 性能前置: 本机无 ripgrep 时走脚本内降级路径; 该路径原为 O(待查名 × 全仓字节)
# (实测 13 分钟不收敛), 现已改为单遍切词建索引 → O(全仓字节 + 待查名).
if command -v python3 >/dev/null 2>&1 && [ -f "$PROJECT_ROOT/scripts/audit_unwired_pub_fn.py" ]; then
    mark_leg "unwired_pub_fn"
    step "0.5m/6 未接线公共 API audit (P-13, --selftest + --strict)"
    if python3 "$PROJECT_ROOT/scripts/audit_unwired_pub_fn.py" --selftest 2>&1 | tail -2 &&
        python3 "$PROJECT_ROOT/scripts/audit_unwired_pub_fn.py" --strict 2>&1 | tail -24; then
        ok "audit_unwired: 自测通过, 无未接线 syscall 编号, 且无未分类零引用 pub fn"
    else
        err "audit_unwired: 自测失败, 或 R2 未分发 syscall 编号 (CRITICAL), 或未分类零引用 pub fn / 零引用 pub mod (--strict 阻断)"
    fi
else
    audit_leg_missing "unwired_pub_fn" "$PROJECT_ROOT/scripts/audit_unwired_pub_fn.py"
fi

# ── 0.5m2 P-53 F9 死代码注释审计 (全仓) ─────────────────────────
# F9 原文的检查方式只有「Rust 编译器 dead_code lint」, 而 rustc 只覆盖被编译到的路径
# (feature 关闭 / cfg 掩码下的区域无人可见); 仓内原有兜底仅是 4 份 host-tests 里按
# 手抄文件清单跑的 grep. 本腿补上全仓执法路径:
#   · dead_code / unused / unused_* 抑制 = 硬零, 不进基线 (唯一两处真实存量已消除);
#   · clippy 抑制族同属 F9 射程 (用户 2026-10-23 裁定), 存量 1661 处冻结在机器派生
#     侧车 audit_dead_code_comment.baseline.json (逻辑属性行口径; 单行口径的 292 会
#     漏计仓内既有的折行 `#[expect(clippy::…, reason = "…")]` 形态), 清零归 P-64;
#     新增/减少均双向阻断.
# 判定按**属性位置**锚定, 注释与字符串字面量里的同形文本不误报 (自测 12 例覆盖).
if command -v python3 >/dev/null 2>&1 && [ -f "$PROJECT_ROOT/scripts/audit_dead_code_comment.py" ]; then
    mark_leg "dead_code_comment"
    step "0.5m2/6 F9 死代码注释 audit (P-53)"
    set +e
    DC_OUT=$(python3 "$PROJECT_ROOT/scripts/audit_dead_code_comment.py" --self-test 2>&1)
    DC_RC=$?
    set -e
    printf '%s\n' "$DC_OUT" | tail -3
    if [ "$DC_RC" -ne 0 ]; then
        err "dead_code_comment: 检测器自检失败 (exit=$DC_RC), 门禁不可信"
    fi
    set +e
    DC_OUT=$(python3 "$PROJECT_ROOT/scripts/audit_dead_code_comment.py" 2>&1)
    DC_RC=$?
    set -e
    printf '%s\n' "$DC_OUT" | tail -24
    if [ "$DC_RC" -eq 0 ]; then
        ok "dead_code_comment: 死代码抑制 0 处, clippy 抑制与冻结基线逐项一致"
    else
        err "dead_code_comment: 死代码抑制存在, 或 clippy 抑制与基线不符 (exit=$DC_RC)"
    fi
else
    audit_leg_missing "dead_code_comment" "$PROJECT_ROOT/scripts/audit_dead_code_comment.py"
fi

# ── 0.5m3 PF-12b mm 指针写点对账 (跨进程 maps 的锁纪律) ──────────
# 跨进程 `/proc/<pid>/maps` 的安全性只依赖一条纪律: `Process::mm` 的每一次写 /
# 注销都与读侧「进程表锁内 load + mm_retain」互斥. 漏一处 (例如 exec 换表忘了
# 入锁) 就是 UAF, 但功能测试构造不出那个窗口 —— QEMU 里进程不会恰好在你读
# maps 的那一瞬间 exec, 单测也排不出那个交错. 故本腿不判行为, 只判**写点全集**:
# 按「文件 × 类别」计数与 scripts/mm_swap_points.json 双向对账, 未登记写点 /
# 计数漂移 / 理由为空 / 清单里的点消失 四种形态都红; 清单缺失或扫描面为 0
# 走 fail-closed (P-81 乙).
if command -v python3 >/dev/null 2>&1 && [ -f "$PROJECT_ROOT/scripts/audit_mm_swap_points.py" ]; then
    mark_leg "mm_swap_points"
    step "0.5m3/6 mm 指针写点对账 (PF-12b)"
    set +e
    MSP_OUT=$(python3 "$PROJECT_ROOT/scripts/audit_mm_swap_points.py" 2>&1)
    MSP_RC=$?
    set -e
    printf '%s\n' "$MSP_OUT" | tail -8
    if [ "$MSP_RC" -eq 0 ]; then
        ok "mm_swap_points: mm 写点与清单逐项一致 (无未登记写点)"
    else
        err "mm_swap_points: 未登记写点 / 计数漂移 / 理由为空 / 清单漂移 (fail-closed)"
    fi
else
    audit_leg_missing "mm_swap_points" "$PROJECT_ROOT/scripts/audit_mm_swap_points.py"
fi

# ── 0.5n 审计腿到位性单点断言 (P-46 乙) ─────────────────────────
# 甲把「腿静默消失」变成该腿位置的硬失败; 本段是第二道: 期望清单与实际到位清单
# 逐项比对. 位置在 quick 早退分支之前 ⇒ 两档都判. 期望清单是手写字面, 由
# host-tests 的 test_audit_sh_audit_legs_are_fail_closed 与 AGENTS.md §2.2 强制
# 名单互校 (删 else / 删 mark_leg / 删本断言, 三者任一都转红).
step "0.5n/6 审计腿到位性断言 (P-46)"
AUDIT_MISSING_LEGS=""
for want_leg in $AUDIT_REQUIRED_LEGS; do
    case " $AUDIT_RUN_LEGS " in
        *" $want_leg "*) ;;
        *) AUDIT_MISSING_LEGS="${AUDIT_MISSING_LEGS} $want_leg" ;;
    esac
done
AUDIT_LEG_TOTAL=$(set -- $AUDIT_REQUIRED_LEGS; echo $#)
if [ -z "$AUDIT_MISSING_LEGS" ]; then
    ok "审计腿到位: ${AUDIT_LEG_TOTAL}/${AUDIT_LEG_TOTAL} (无静默跳过)"
else
    err "审计腿未到位:${AUDIT_MISSING_LEGS} —— 共 $(echo $AUDIT_MISSING_LEGS | wc -w) 条 (fail-closed, 不接受假绿)"
fi

# ── 1. 双架构 check ─────────────────────────────────────────────
step "1/6 双架构 cargo check (x86_64 + aarch64)"
pushd src/rust > /dev/null
unset RUSTC_WRAPPER
for target in x86_64-unknown-none aarch64-unknown-none-softfloat; do
    echo -e "${BLUE}[audit] target=${target}${NC}"
    # 方案 D: kernel 独立 crate, 裸机 check 指向 kernel manifest (edgine 壳仅 host).
    if cargo check --manifest-path ../kernel/Cargo.toml --target "${target}" --target-dir ../../other/target "${BUILD_STD_CFG[@]}" 2>&1 | tail -3; then
        ok "${target}: check passed"
    else
        err "${target}: check FAILED"
    fi
done
popd > /dev/null

# ── 2. Clippy pedantic (x86_64 + aarch64) ──────────────────────
step "2/6 Clippy pedantic (内核 x86_64 + aarch64 lib, 及 host-tests / src/user / 壳 / edgine-abi)"
pushd src/rust > /dev/null
unset RUSTC_WRAPPER
# B01-28 修复: clippy 命令与 CI (ci-x86.yml clippy-pedantic job) 对齐:
#   + --release: dev 模式会编译诊断代码 (nvme similar_names 假阳性等), 与 CI 一致用 release
#   + 无 cast_* 豁免: P-64 清零工程逐族撤除 (7a `cast_possible_wrap` /
#     7b `cast_sign_loss` / 7c `cast_possible_truncation` / 7d `cast_precision_loss`),
#     源码零 `as` 回绕 / 丢符号 / 窄化 / 精度损失写法, 数值换算一律走
#     `privileged::lib::intcast` 或 `functions::intcast` 的位级助手
#   + 去掉 -W clippy::cargo: 依赖多版本 bitflags 会误报, CI 未启用
#   + -D warnings 保留更强门禁 (任何 warning 阻断, 见 B01-16)
# B01-16 修复: 加 -D warnings 让任何 warning 阻断 CI, 失败走 err 而非仅警告.
# 原代码 `if cmd | tail; then ok; else warn; fi` 中 `tail` 退出 0 总是成功,
# 即使 cargo clippy 失败也被掩盖 (P0-05 类问题).
# P-52 甲: 双架构循环 —— x86_64 单架构时 src/kernel 里 147 处
# `target_arch = "aarch64"` 门控代码完全不经 clippy. 远端 ci-x86.yml 本有一条
# aarch64 clippy 步骤, 但本仓仅 Gitee、workflow 从不执行 ⇒ 不能代替本地门禁.
# 成本实测: aarch64 维 RC=0 (0 诊断), 增量 CPU ≈14s; build-std 由步骤 1 的
# 双架构 check 先行构建, 本维只重编 kernel crate. 与步骤 1 同形 (两档都跑).
# 门禁健康度收敛 批5g: src/kernel 树的 SAFETY 存量已清零 (批5d mm+sync / 批5e
# arch+cpu+idt+boot / 批5f net+driver+egdf / 批5g 其余), 故内核双架构腿与 host-tests
# (批5c) / src/user (批5b) 同形, 由 audit_safety_debt 的存量棘轮转**硬执法**: 新增无
# SAFETY 的 unsafe 块 / unsafe impl 在门槛 2 即红, 不必等 full 档棘轮. lint 名显式点名
# 是必需的 —— undocumented_unsafe_blocks 默认 allow, 单靠 `-D warnings` 升不动它.
# 射程口径: 本腿只判块 / impl 两面; pub unsafe fn / unsafe trait 由 missing_safety_doc
# (已被 -D warnings 升硬) 判, unsafe extern / 函数指针引用面由 audit_safety_coverage 判.
# 2026-12-21: 四树与 feature 维 clippy 腿统一追加 `-D clippy::allow_attributes`
# 与 `-D clippy::allow_attributes_without_reason`: 当前零 allow/expect 抑制基线,
# 新增抑制只能走 `#[expect(..., reason = "...")]` 并在审计侧车登记, 防止无理由
# `#[allow]` 绕过 F9; 全腿显式点名 (两者默认 allow, `-D warnings` 升不动).
# 2026-12-22: 同批追加 8 个当前全腿零存量、内核收益明确的 lint:
# large_stack_frames / ptr_offset_with_cast / transmute_ptr_to_ref /
# panic_in_result_fn / unwrap_in_result / todo / unimplemented / dbg_macro.
# 后续任一项产生诊断即红, 不新增基线例外; mem_forget 与 multiple_unsafe_ops_per_block
# 未在此批 (分别有 1 处刻意 disarm 与 413 处存量, 单列处理).
for target in x86_64-unknown-none aarch64-unknown-none-softfloat; do
    # 捕获式退出码 (B01-25 惯用法): `if cmd | tail` 在 pipefail 下失败即走 else,
    # 于是 "失败 (exit=…)" 分支不可达、真因被「执行异常」吞掉 (P-55 同族).
    set +e
    CLIPPY_OUT=$(cargo clippy --manifest-path ../kernel/Cargo.toml --workspace --release --lib --bins --examples --target "${target}" --target-dir ../../other/target \
        "${BUILD_STD_CFG[@]}" \
        -- -D warnings -D clippy::pedantic -D clippy::undocumented_unsafe_blocks -D clippy::allow_attributes -D clippy::allow_attributes_without_reason -D clippy::large_stack_frames -D clippy::ptr_offset_with_cast -D clippy::transmute_ptr_to_ref -D clippy::panic_in_result_fn -D clippy::unwrap_in_result -D clippy::todo -D clippy::unimplemented -D clippy::dbg_macro 2>&1)
    CLIPPY_RC=$?
    set -e
    printf '%s\n' "$CLIPPY_OUT" | tail -10
    if [ "$CLIPPY_RC" -eq 0 ]; then
        ok "clippy pedantic (${target}): passed"
    else
        err "clippy pedantic (${target}) 失败 (exit=$CLIPPY_RC, 见上方输出)"
    fi
done
popd > /dev/null

# ── 2 续. Clippy pedantic 四树扩围 (P-63 甲) ──────────────────
# 病灶: 步骤 2 的 `-D clippy::pedantic` 只覆盖 src/kernel 三成员 (kernel /
# kernel-privileged / kernel-functions), 于是 host-tests / src/user / src/rust 壳 /
# edgine-abi 四树长期只受「默认 clippy + rustfmt」约束. 实测存量 (2026-10-30 读数,
# 判据 = 本腿同款命令去掉 `-D`): host-tests 1199 条 / src/user 444 条 pedantic 诊断,
# 现已清零 —— 清零读数本身就是本腿的负控 (同一命令形态在清零前能数出四位数诊断).
#
# 形态要点 (均为实测约束, 改动前先复现):
#   · host-tests 必须 `--all-targets`: 存量绝大多数在 tests/ 集成用例里, 只 lint lib
#     会退化成假绿;
#   · src/user **不得** `--all-targets`: 该 workspace 的 bin 成员都是裸机 crate
#     (无 test harness), 该开关直接 E0463 (can't find crate for `test`) +
#     缺 `#[panic_handler]`; 改用 `--workspace` 覆盖全部成员 (成员清单单源 =
#     src/user/Cargo.toml 的 [workspace].members; 勿在本注释写死数字),
#     且必须双架构 —— aarch64 腿曾暴露 x86_64 单架构
#     看不到的未用导入 (`#[cfg(target_arch = "x86_64")]` 探针的 ABI 常量);
#     `lib` 成员的内联单测不在本腿射程, 另跑 `cd src/user/lib && cargo test`;
#   · edgine-abi 是独立 workspace (不是 kernel 成员), 步骤 2 的 `--workspace` 与
#     cargo 的 RUSTC_WORKSPACE_WRAPPER 语义都覆盖不到它, 必须单独点名;
#   · 四腿一律 `--no-deps`: path 依赖 (kernel / userlib) 的诊断已由步骤 2 与本腿其它
#     成员负责, 不 `--no-deps` 会把同一诊断重复计数, 读数失真.
# host-tests 树的 SAFETY 面已清零 (门禁健康度收敛 批5c), 故与 src/user 同形由存量棘轮
# 转硬执法: 新增无 SAFETY 的 unsafe 块 / unsafe impl 在门槛 2 即红. lint 名显式点名是
# 必需的 —— undocumented_unsafe_blocks 默认 allow, 单靠 `-D warnings` 升不动它.
set +e
HT_CLIPPY_OUT=$(cargo clippy --manifest-path host-tests/Cargo.toml --release --all-targets --no-deps \
    --target-dir other/target -- -D warnings -D clippy::pedantic -D clippy::undocumented_unsafe_blocks -D clippy::allow_attributes -D clippy::allow_attributes_without_reason -D clippy::large_stack_frames -D clippy::ptr_offset_with_cast -D clippy::transmute_ptr_to_ref -D clippy::panic_in_result_fn -D clippy::unwrap_in_result -D clippy::todo -D clippy::unimplemented -D clippy::dbg_macro 2>&1)
HT_CLIPPY_RC=$?
set -e
printf '%s\n' "$HT_CLIPPY_OUT" | tail -10
if [ "$HT_CLIPPY_RC" -eq 0 ]; then
    ok "clippy pedantic (host-tests, --all-targets): passed"
else
    err "clippy pedantic (host-tests) 失败 (exit=$HT_CLIPPY_RC, 见上方输出)"
fi

# src/user 树的 SAFETY 面已清零 (门禁健康度收敛 批5b), 故该树不再靠 audit_safety_debt
# 的存量棘轮, 直接在 clippy 腿里 `-D` 转硬执法: 新增无 SAFETY 的 unsafe 块 / unsafe impl
# 在门槛 2 即红. lint 名显式点名是必需的 —— undocumented_unsafe_blocks 默认 allow,
# 单靠 `-D warnings` 不会把它升成错误.
for target in x86_64-unknown-none aarch64-unknown-none; do
    set +e
    USER_CLIPPY_OUT=$(cargo clippy --manifest-path src/user/Cargo.toml --release --workspace --no-deps \
        --target "${target}" -- -D warnings -D clippy::pedantic -D clippy::undocumented_unsafe_blocks -D clippy::allow_attributes -D clippy::allow_attributes_without_reason -D clippy::large_stack_frames -D clippy::ptr_offset_with_cast -D clippy::transmute_ptr_to_ref -D clippy::panic_in_result_fn -D clippy::unwrap_in_result -D clippy::todo -D clippy::unimplemented -D clippy::dbg_macro 2>&1)
    USER_CLIPPY_RC=$?
    set -e
    printf '%s\n' "$USER_CLIPPY_OUT" | tail -10
    if [ "$USER_CLIPPY_RC" -eq 0 ]; then
        ok "clippy pedantic (src/user, ${target}): passed"
    else
        err "clippy pedantic (src/user, ${target}) 失败 (exit=$USER_CLIPPY_RC, 见上方输出)"
    fi
done

# src/rust 壳、edgine-abi 与 egfs-uapi 都跑 host target: 壳是 host-tests 引用的
# rlib 门面, edgine-abi 与 egfs-uapi 是内核态/用户态共享的常量与 UAPI 单源
# (零依赖), 均不含裸机专属顶层约束.
for SHELL_MANIFEST in src/rust/Cargo.toml src/rust/edgine-abi/Cargo.toml src/rust/egfs-uapi/Cargo.toml; do
    set +e
    SHELL_CLIPPY_OUT=$(cargo clippy --manifest-path "$SHELL_MANIFEST" --release --no-deps \
        --target-dir other/target -- -D warnings -D clippy::pedantic -D clippy::allow_attributes -D clippy::allow_attributes_without_reason -D clippy::large_stack_frames -D clippy::ptr_offset_with_cast -D clippy::transmute_ptr_to_ref -D clippy::panic_in_result_fn -D clippy::unwrap_in_result -D clippy::todo -D clippy::unimplemented -D clippy::dbg_macro 2>&1)
    SHELL_CLIPPY_RC=$?
    set -e
    printf '%s\n' "$SHELL_CLIPPY_OUT" | tail -10
    if [ "$SHELL_CLIPPY_RC" -eq 0 ]; then
        ok "clippy pedantic (${SHELL_MANIFEST}): passed"
    else
        err "clippy pedantic (${SHELL_MANIFEST}) 失败 (exit=$SHELL_CLIPPY_RC, 见上方输出)"
    fi
done

# ── 2b. Clippy feature 维 (kernel_test + host-test, J-01/G-02/G-18) ──
# J-01 (2026-09-08): E-03 同源双编译后 feature 门控代码 lint 纳入门槛.
# host target 运行 (避开裸机 build.rs 产物检查), 与 ci-x86.yml clippy-pedantic
# job 对齐. 两维清理后零 unfulfilled 作为门槛 (G-02 合并).
step "2b/6 Clippy feature 维 (kernel_test + host-test, host target)"
# 门禁健康度收敛 批5g: feature 维同样显式 `-D` 点名 undocumented_unsafe_blocks.
# 理由 = audit_safety_debt 的七腿**不带 feature**, 故 `#[cfg(feature = "kernel_test")]`
# 门控的 unsafe 块从来不在棘轮读数里 (批5g 实测该面另有 5 处: privileged/tests/test_mm.rs
# 2 + privileged/timer/hrtimer.rs 1 + lib.rs 2, 已同批补写). 只翻步骤 2 会留下这个
# feature 门控盲区, 故本腿一并翻硬执法; host-test 维实测本就 0 处.
for FEATURE in kernel_test host-test; do
    # 方案 D: feature 维 clippy 指向 kernel manifest (host target, 门控代码 lint)
    # 捕获式退出码 (B01-25 惯用法, P-55 ②): `if cmd | tail` 在 pipefail 下失败即走
    # else, 于是 "失败 (exit=…)" 分支不可达、真因被「执行异常」吞掉.
    set +e
    FEATURE_CLIPPY_OUT=$(cargo clippy --manifest-path "$PROJECT_ROOT/src/kernel/Cargo.toml" --workspace --features "$FEATURE" --lib \
        --target-dir "$PROJECT_ROOT/other/target" \
        -- -D warnings -D clippy::pedantic -D clippy::undocumented_unsafe_blocks -D clippy::allow_attributes -D clippy::allow_attributes_without_reason -D clippy::large_stack_frames -D clippy::ptr_offset_with_cast -D clippy::transmute_ptr_to_ref -D clippy::panic_in_result_fn -D clippy::unwrap_in_result -D clippy::todo -D clippy::unimplemented -D clippy::dbg_macro 2>&1)
    FEATURE_CLIPPY_RC=$?
    set -e
    printf '%s\n' "$FEATURE_CLIPPY_OUT" | tail -10
    if [ "$FEATURE_CLIPPY_RC" -eq 0 ]; then
        ok "clippy ${FEATURE} 维: passed"
    else
        err "clippy ${FEATURE} 维失败 (exit=$FEATURE_CLIPPY_RC, 见上方输出)"
    fi
done

# ── 2c. rustfmt 风格门禁 (全仓四 crate) ────────────────────────
# 长期修复 (2026-10-03): 此前本地 audit 不跑 fmt, 导致 kernel 39 hunks 漂移长期
# 不可见 (仅 CI 暴露且已被忽略). 现与 ci-x86.yml clippy-pedantic job 对齐, 覆盖
# kernel / host-tests / edgine 壳; rustfmt.toml 与 rust-toolchain.toml 均在仓库根.
# 补入 src/user (2026-10-09): 用户态七 crate 此前不受任何 fmt 门禁, 漂移静默积累.
step "2c/6 rustfmt 风格门禁 (kernel + host-tests + edgine 壳 + user 态)"
# P-71: src/kernel 已是 workspace, 用 `-p` 显式点名 kernel + kernel-privileged +
# kernel-functions 三个成员.
# 不用 `--all`: 该开关会连带格式化 path 依赖 (vendored smoltcp 虽已 exclude 仍被
# `--all` 的「本地路径依赖」语义波及), 破坏「smoltcp 锁定, 仅升级时动」的口径.
if cargo fmt --manifest-path src/kernel/Cargo.toml -p kernel -p kernel-privileged -p kernel-functions -- --check; then
    ok "fmt: src/kernel/Cargo.toml (kernel + kernel-privileged + kernel-functions) 通过"
else
    err "fmt: src/kernel/Cargo.toml 存在格式漂移 — 运行 cargo fmt --manifest-path src/kernel/Cargo.toml -p kernel -p kernel-privileged -p kernel-functions 修复"
fi
for FMT_MANIFEST in host-tests/Cargo.toml src/rust/Cargo.toml src/rust/egfs-uapi/Cargo.toml src/user/Cargo.toml; do
    if cargo fmt --manifest-path "$FMT_MANIFEST" -- --check; then
        ok "fmt: ${FMT_MANIFEST} 通过"
    else
        err "fmt: ${FMT_MANIFEST} 存在格式漂移 — 运行 cargo fmt --manifest-path ${FMT_MANIFEST} 修复"
    fi
done

if [ "$MODE" = "quick" ]; then
    report_unexecuted_legs
    report_mode_boundary
    echo -e "\n${GREEN}━━━ audit (quick) 完成 ━━━${NC}"
    exit 0
fi

# ── 2d. 内核 release 维 compile-only (P-44 测试维 + P-51 feature 维) ──
# 门槛 6 的判据是 debug 配方 (Makefile 的 test-kernel-host, 不带 --release). release 测试维
# 自 P-43 起「可编译、可运行、零警告」, 但**此前不由任何门禁编译** —— 于是谁把测试侧 cfg
# 改回与被测代码掩码不同形, 全部门槛照样全绿: 修好的病灶没有回归锁.
# P-51 同族缺口: lockdep 的 cfg 全形如 any(debug_assertions, feature = "lockdep") ——
# A-1 (2026-11-08 全量常开) 起默认 release 构建即点亮它, 该 feature 维因此与默认构建同形
# (保留作转发链断链的显式复跑); e1000-real-hw 的真实硬件分支仍只在该 feature 下编译.
# 判据与实现分别见 scripts/check_kernel_test_release_dim.sh 与
# scripts/check_kernel_feature_release_dims.sh 顶部 (两条: 编译退出码 0 + 本 crate 零告警;
# 只编译不跑用例 ⇒ 不产出覆盖读数, 不得读成覆盖达成).
# 置于 quick 早退分支之后 = 仅 full 执行 (增量成本: kernel crate 按 feature 组合重编).
step "2d/6 内核 release 维 compile-only (P-44 测试维 + P-51 feature 维)"
# 捕获式退出码 (B01-25 惯用法, P-55 ②): `if cmd | tail` 在 pipefail 下失败即走 else,
# 「失败 (exit=…)」分支不可达、真因被「执行异常」吞掉.
set +e
RELEASE_DIM_OUT=$("$PROJECT_ROOT/scripts/check_kernel_test_release_dim.sh" 2>&1)
RELEASE_DIM_RC=$?
set -e
printf '%s\n' "$RELEASE_DIM_OUT" | tail -40
if [ "$RELEASE_DIM_RC" -eq 0 ]; then
    ok "内核测试 release 维: 编译通过 + 本 crate 零告警"
else
    err "内核测试 release 维检查失败 (exit=$RELEASE_DIM_RC, 见 scripts/check_kernel_test_release_dim.sh 输出)"
fi

set +e
FEATURE_DIM_OUT=$("$PROJECT_ROOT/scripts/check_kernel_feature_release_dims.sh" 2>&1)
FEATURE_DIM_RC=$?
set -e
printf '%s\n' "$FEATURE_DIM_OUT" | tail -40
if [ "$FEATURE_DIM_RC" -eq 0 ]; then
    ok "内核 feature release 维 (lockdep + e1000-real-hw): 编译通过 + 本 crate 零告警"
else
    err "内核 feature release 维检查失败 (exit=$FEATURE_DIM_RC, 见 scripts/check_kernel_feature_release_dims.sh 输出)"
fi

# ── 2e. 存量审计腿接入 (P-49) ─────────────────────────────────
# 用户裁定「丙・六脚本全接入 full」. P-49 时六条腿分两种形态; P-58 收口后八条腿全部阻断,
# P-59 追加第 9 条 (missing_docs_debt)、P-79 追加第 10 条 (vacuous_needle) 亦阻断, 批4 以
# safety_debt 置换退役的 reverse_deps 后仍十条, C1 追加第 11 条 (safety_content) —— 现
# 十一条腿无一有豁免分支:
#   P-49 的报告腿 obsolete_naming 当时用的是旧扫描脚本 (P-58 后更名为 `scan_obsolete_naming.py`) —— 默认无条件
#   退 0, 只有 --actionable-only 才判退出码, 而那口径 53 处里 46 处是扫描器自身源文本、
#   另有大量 plan/report 历史正文, 读数不收敛 ⇒ 只能作报告腿. P-58 裁定「校正 + 升阻断」:
#   改为受控文本全量扫描 (git ls-files, 含无扩展名的 Makefile 与 .asm)、docs/plan 与
#   docs/report 历史面 KEEP、自命中豁免、二值退出且读取失败 fail-closed; 检测器自检是
#   每次扫描的前置断言 (自检失败退 2, 不给「零违规」). 该腿由此无豁免分支: 非零即 err.
# 存在性包装沿用 P-46 甲形态 (缺 python3 / 缺脚本一律 audit_leg_missing 硬失败), 包装位
# 点数与 audit_leg_missing 调用数由 host-tests 结构锁互校, 新增裸包装即红.
# 每条腿在 `cd "$PROJECT_ROOT"` 的子 shell 里调起, 不借外层 cwd: 本组腿的扫描根与 JSON
# 落点都按脚本自身口径解析 (audit_feature_semantics.py:37-38 用相对路径, :521 写
# other/target/audit/), 而本文件在 2e 前后有 pushd/popd (步骤 1/2 与 Lockbud) —— 一旦
# 有人在别处补一对 pushd 而忘记 popd, 借 cwd 的腿会读错根 (实测 cwd=/ 时该腿 RC=2).
# 置于 quick 早退分支之后 = 仅 full 执行. 耗时逐腿实测 (门禁健康度收敛 批4 名额置换后十腿
# 连跑合计 43.3s; C1 追加的 safety_content 是纯文本扫描, 实测 0.2s, 十一腿总耗时量级不变.
# 批4 热跑 / 起始 load avg 0.66: implicit_deps 1.5 / implicit_deps_selftest 6.1 /
# audit_selftest 2.3 / feature_semantics 0.1 / safety_debt 1.4 / public_api_docs 5.8 /
# missing_docs_debt 11.8 / smoltcp_purity 10.1 / obsolete_naming 1.4 / vacuous_needle 2.8;
# 绝对值随负载与缓存浮动, 只有量级可比 —— P-49 当年空闲机八腿合计 ~14.5s, 上一轮九腿在
# load ~17 下合计 37.0s).
# 第 10 条 vacuous_needle (2026-11-07) 亦纯文本扫描: 一次 git ls-files + 全仓 .rs 读一遍,
# 实测 1.8s (820 个受检文件). 它与 obsolete_naming 同为「扫描面 = 受控文件全集」的腿,
# 差异在取数范围: 本腿只取 .rs (判据是 Rust 断言形态), 且用 `--cached --others
# --exclude-standard` 把未提交的在制品一并纳入 —— 已 staged 但没提交的恒真针同样是红.
# 只有 smoltcp_purity 涉网, 且**日常档零网络**: 它读入库的 smoltcp.manifest
# (95 条逐文件 hash) 做纯本地比对, 每次跑出的验证项数恒定, 不随网络浮动;
# 上游时效性 (该 tag/.crate 今天是否仍指向同样内容) 只在 AUDIT_RELEASE=1 时
# 追加 --require-upstream 去查, 那一层**不可达即红, 不降级** —— 旧实现是日常档
# 浅克隆 + ls-remote, 不可达时降级成 WARN, 验证项从 3 条塌到 1 条而收尾仍报
# 「未执行腿数: 0」, 属读数静默缩水.
# public_api_docs 在 P-59 裁定 ② 后每次裸调都要逐 pub fn 判 impl 归属 (默认面硬零 + impl 面
# 对账同源于一次扫描): 两面若靠 --strict 分流, 2e 的无参调起永远只判得到默认面, 533 处存量
# 便没有执法点.
# 十一条腿里**两条真编译**: missing_docs_debt 与 safety_debt (其余九条都是纯文本扫描,
# 无改动时不会更贵), 故也只有这两条受前序改动影响. missing_docs_debt: 刚动过 src/kernel 时实测 15.8s,
# 无改动热跑 7.7s, 首跑冷启 30.2s (批4 十腿连跑里热跑 11.8s). 它跑
# `cargo clippy … -- -Dmissing_docs` 取编译器读数, 需工具链在位 (缺 cargo ⇒ RC=2
# 转红, 与本文件步骤 2d 同语义), 并用独立 target 目录 other/target/audit-missing-docs
# (实测 143M) 而非主目录: 尾旗标参与 cargo 的 unit fingerprint, 借主目录会把门槛 1/2 的全部
# 产物判脏 (实测主目录门槛形 clippy 被搅脏后重编 kernel lib), 隔离目录只付自己的冷启动.
# safety_debt (批3 实装 / 批4 接入) 同型但更贵: 取**七腿位点并集** (kernel 双架构 + host-tests
# + src/user 双架构 + 壳 + edgine-abi), 每腿一个独立 target 目录
# other/target/audit-safety-debt/<腿> (七目录合计实测 510M), 只开
# `-W clippy::undocumented_unsafe_blocks` 一个 lint (不带 -D warnings / pedantic, 否则读数混入
# 无关诊断). 批3 实测冷启 90s, 全 Fresh 热跑 ~1s (批4 十腿连跑里 1.4s); 每腿读数行自报
# 「真编译」或「Fresh」, 不把缓存跑当成真编译凭据 —— 本工具链对 Fresh unit 复播诊断 (L5),
# 脚本另有「读数 0 + 债册非零 + 七腿全 Fresh」的塌缩守卫, 疑似即 fail-closed 不生成基线.
step "2e/6 存量审计腿接入 (P-49)"
for P49_SPEC in $AUDIT_REQUIRED_LEGS_FULL; do
    P49_LEG="${P49_SPEC%%:*}"
    P49_SCRIPT="${P49_SPEC##*:}"
    mark_leg_full "$P49_LEG"
    # 腿级附加参数: 只有 smoltcp_purity 有档位差分 —— 发布模式才去查上游时效性
    P49_LEG_ARGS=""
    if [ "$P49_LEG" = "smoltcp_purity" ] && [ "$AUDIT_RELEASE" = "1" ]; then
        P49_LEG_ARGS="--require-upstream"
    fi
    if command -v python3 >/dev/null 2>&1 && [ -f "$PROJECT_ROOT/scripts/$P49_SCRIPT" ]; then
        if (cd "$PROJECT_ROOT" && python3 "scripts/$P49_SCRIPT" $P49_LEG_ARGS) 2>&1 | tail -25; then
            ok "审计腿 ${P49_LEG}: 通过"
        else
            err "审计腿 ${P49_LEG} 失败 (scripts/${P49_SCRIPT} 非零退出)"
        fi
    else
        audit_leg_missing "$P49_LEG" "$PROJECT_ROOT/scripts/$P49_SCRIPT"
    fi
done

# 到位断言 (full 档): 清单点名的腿必须逐条 mark 过, 否则该腿是被摘掉的而非"跑输了".
AUDIT_MISSING_LEGS_FULL=""
for want_leg_full in $AUDIT_REQUIRED_LEGS_FULL; do
    case " $AUDIT_RUN_LEGS_FULL " in
        *" ${want_leg_full%%:*} "*) ;;
        *) AUDIT_MISSING_LEGS_FULL="${AUDIT_MISSING_LEGS_FULL} ${want_leg_full%%:*}" ;;
    esac
done
AUDIT_LEG_FULL_TOTAL=$(set -- $AUDIT_REQUIRED_LEGS_FULL; echo $#)
if [ -z "$AUDIT_MISSING_LEGS_FULL" ]; then
    ok "P-49 存量审计腿到位: ${AUDIT_LEG_FULL_TOTAL}/${AUDIT_LEG_FULL_TOTAL} (无静默跳过)"
else
    err "P-49 存量审计腿未到位:${AUDIT_MISSING_LEGS_FULL} (fail-closed, 不接受假绿)"
fi

# ── 2f. 性能指标测试腿 (绝对预算) ─────────────────────────────
# 用户裁定 (2026-11-04): 「性能门禁」改形态为「性能指标测试项」—— 判据从「与单份
# 基线读数比 15%」换成每项一个**绝对预算** (host-tests/benches/baseline.json 的
# budget_ns_per_op, 由 scripts/record_bench_baseline.py 按「中位读数 × 10 向上取整
# 到两位有效数字」钉). 换形的实测理由: 相对判据把宿主当下的状态也读成回归 —— 同一
# 份代码交替 5 轮实测 2/5–3/5 假红且红项随 load 轮换; 而 24 项里 13 项的总测量窗
# < 1ms、唯一 ≥10ms 的 bitmap_scan (45ms 窗) 也出现过 +20% 摆幅 ⇒ 放大窗口救不了
# 相对判据, 只有把判据从「比大小」换成「量级上界」才既留检出面又不产假红.
# 本腿不写进 AUDIT_REQUIRED_LEGS / AUDIT_REQUIRED_LEGS_FULL: 两处清单分别按「两档都
# 断言到位」(quick 会恒红) 与「python3 scripts/<name>.py」的调用形态硬编码, 一条
# cargo 腿进任一处都会让对账失真. 判据侧的接线锁见 host-tests/tests/perf_metric_test.rs.
# 必须 --release: make test-host 是 debug 档 (Makefile 的 cargo test --quiet), 拿
# release 读数钉下的预算去判 debug 实测只会造出与代码无关的假红.
step "2f/6 性能指标测试腿 (release 实测 vs 绝对预算)"
set +e
PERF_METRIC_OUT=$( (cd "$PROJECT_ROOT/host-tests" && cargo test --release --test perf_metric_test -- --nocapture) 2>&1)
PERF_METRIC_RC=$?
set -e
mkdir -p "$PROJECT_ROOT/other/build/log"
printf '%s\n' "$PERF_METRIC_OUT" > "$PROJECT_ROOT/other/build/log/audit_perf_metric.log"
printf '%s\n' "$PERF_METRIC_OUT" | tail -32
if [ "$PERF_METRIC_RC" -eq 0 ]; then
    ok "性能指标测试腿: 条目全部在绝对预算内 (整表读数 other/build/log/audit_perf_metric.log)"
else
    err "性能指标测试腿失败 (exit=$PERF_METRIC_RC, 整表读数 other/build/log/audit_perf_metric.log)"
fi

# ── 2g. 文档路径新鲜度腿 (check_doc_paths) + 注释承诺索引腿 + let _ 丢弃腿 ──────
# 注释承诺索引 (R3-1): 把 SIMPLIFIED / 缺口注释变成 JSON 索引, 并对新增 SIMPLIFIED
# 强制三段格式; 存量未达标项冻结在 tools/comment-promise-baseline.json, 只拦新增.
# 该工具在 tools/ 而非 scripts/, 不匹配 P-69 对账的 `(?:audit|scan)_` 脚本名正则,
# 故 standalone 不触发反向对账.
# 用户裁定 (2026-11-13, 路径甲「保留 + 扩围 + 接门禁」): tools/check_doc_paths.py 原为
# 按需辅助工具 (零 CI 调用者, AGENTS §6 旧口径「未接入 CI」), 现升为 full 档阻断腿.
# 判据 = 「必须与代码同步」的文档 (docs/explain + docs/design + 四根文档) 里的源码路径
# 引用是否真实存在, 两形态都判: 反引号 `src/...rs` 与 markdown 链接 [文字](src/...rs)
# (后者是本仓主力引用风格, 数量远多于反引号). 设计册计划新建模块 (git 全历史零命中)
# 免报, 退役文件引用照报 (#255 判别器, 发现式不设人工白名单).
# 本腿不写进 AUDIT_REQUIRED_LEGS / AUDIT_REQUIRED_LEGS_FULL: 脚本在 tools/ 不在 scripts/,
# 两处清单的 `scripts/<name>.py` 调用形态硬编码容不下它 (与 2f cargo 腿同理, 见上);
# 也不匹配 P-69 对账的 `(?:audit|scan)_` 脚本名正则, 故 standalone 不触发反向对账.
# 接线形状锁见 host-tests/tests/ci_entrypoint_unified_test.rs.
step "2g/7 文档路径/注释承诺/let _ 丢弃/注释路径/报告计划联动腿"
if command -v python3 >/dev/null 2>&1 && [ -f "$PROJECT_ROOT/tools/check_doc_paths.py" ]; then
    if (cd "$PROJECT_ROOT" && python3 "tools/check_doc_paths.py") 2>&1 | tail -25; then
        ok "文档路径新鲜度腿: 通过 (反引号 + markdown 链接两形态)"
    else
        err "文档路径新鲜度腿失败 (tools/check_doc_paths.py 非零退出)"
    fi
else
    audit_leg_missing "doc_paths" "$PROJECT_ROOT/tools/check_doc_paths.py"
fi

if command -v python3 >/dev/null 2>&1 && [ -f "$PROJECT_ROOT/tools/check_comment_promises.py" ]; then
    if (cd "$PROJECT_ROOT" && python3 "tools/check_comment_promises.py") 2>&1 | tail -25; then
        ok "注释承诺索引腿: 通过 (SIMPLIFIED 新增三段完整, 索引落 other/build/log/comment-promise-index.json)"
    else
        err "注释承诺索引腿失败 (tools/check_comment_promises.py 非零退出)"
    fi
else
    audit_leg_missing "comment_promises" "$PROJECT_ROOT/tools/check_comment_promises.py"
fi

# R3-3: 生产面 `let _ =` 丢弃 effectful 返回值的门禁。存量清零后不再设基线；
# 新增项必须带 `// 忽略理由：...`，否则阻断。工具在 tools/ 下，不触发 P-69 反向对账。
if command -v python3 >/dev/null 2>&1 && [ -f "$PROJECT_ROOT/tools/check_let_underscore.py" ]; then
    if (cd "$PROJECT_ROOT" && python3 "tools/check_let_underscore.py") 2>&1 | tail -25; then
        ok "let _ 丢弃腿: 通过 (生产面 0 违规; 新增须带忽略理由)"
    else
        err "let _ 丢弃腿失败 (tools/check_let_underscore.py 非零退出)"
    fi
else
    audit_leg_missing "let_underscore" "$PROJECT_ROOT/tools/check_let_underscore.py"
fi

# R3-5: 源码注释中的当前态文件路径。报告 42 条陈旧引用中, 当前态部分已修;
# 历史迁移注记（带“原/曾/迁”等词）由工具显式豁免, 不把历史事实当漂移。
if command -v python3 >/dev/null 2>&1 && [ -f "$PROJECT_ROOT/tools/check_comment_paths.py" ]; then
    if (cd "$PROJECT_ROOT" && python3 "tools/check_comment_paths.py" --strict) 2>&1 | tail -25; then
        ok "注释路径腿: 通过 (当前态 0 漂移; 历史迁移注记豁免)"
    else
        err "注释路径腿失败 (tools/check_comment_paths.py --strict 非零退出)"
    fi
else
    audit_leg_missing "comment_paths" "$PROJECT_ROOT/tools/check_comment_paths.py"
fi

# R4-3: 报告—计划联动检查。docs/report 每份报告都必须在
# docs/plan/report-findings-register.md 有登记行；当前 67/67 已登记，strict 基线稳定。
# 默认模式只 warning（新增报告当批观察）；full 用 --strict，新增未登记报告即阻断。
if command -v python3 >/dev/null 2>&1 && [ -f "$PROJECT_ROOT/tools/check_report_plan_links.py" ]; then
    if (cd "$PROJECT_ROOT" && python3 "tools/check_report_plan_links.py" --strict) 2>&1 | tail -25; then
        ok "报告—计划联动腿: 通过 (报告 67/67 已登记, 无悬空/重复)"
    else
        err "报告—计划联动腿失败 (tools/check_report_plan_links.py --strict 非零退出)"
    fi
else
    audit_leg_missing "report_plan_links" "$PROJECT_ROOT/tools/check_report_plan_links.py"
fi

# ── 3. Lockbud 死锁扫描 ───────────────────────────────────────
# P-47 甲「状态分离」: 原写法 `cargo lockbud … || LOCKBUD_RESULT=$?` 的非零结果只打成
# 一句「可能发现潜在问题或工具未安装」的黄字且不改退出码. 本机实测 `command -v
# cargo-lockbud` 为空 ⇒ full 每次都走该合并分支, §2.2 宣称的死锁扫描从未
# 产生过一次读数, 而日志看起来像执行过. 现拆三态:
#   工具缺失 → skip_leg 记入「因环境缺失未执行腿数」(不改退出码, 与 P-55 乙 对 QEMU 的裁定同语义);
#   真跑非零 → err 阻断, 与 §2.2 把该项列为「强制」一致.
# P-56 丙 (2026-10-23 按国内镜像真装一次) 的三条实测订正:
#   ① 装机名两个: `cargo install --path .` 同时产出 `lockbud` (rustc wrapper) 与
#      `cargo-lockbud` (cargo 子命令派发). 本仓调用 `cargo lockbud` 派发的是后者, 故存在性
#      探 `cargo-lockbud`; 但缺 `lockbud` 时 wrapper 起不来, 两个都探.
#   ② 上游硬前提: 项目必须用与 lockbud **同版本**的 nightly 编译 (上游 README). 本机装出的
#      lockbud 内建 rustc = 1.95.0-nightly (efc9e1b50 2026-02-06), 本仓钉 nightly-2026-10-02;
#      在仓库工具链下加载 wrapper 时 `librustc_driver-*.so` dlopen 失败 ⇒ 「已安装」不等于
#      「可执行」. 匹配判据 = 用目标工具链加载一次 wrapper.
#   ③ 调用形态两处缺陷: 派发器把第一个 `--` **之前**的参数塞进 LOCKBUD_FLAGS (lockbud 的 clap
#      解析, 无法识别的 flag 被 unwrap_or_default 静默丢弃), **之后**才原样交给 `cargo build`;
#      原写法没有 `--`, `--manifest-path` 等全被丢弃 ⇒ 退化为在 src/rust 裸跑 `cargo build`,
#      扫不到 kernel. 现补 `--` 分界; 另加 `--exit-code-on-bug` (默认 false, 有发现也退 0,
#      「零发现」会假绿).
# H-1 乙 (2026-10-30 用户裁定): 腿绑 `nightly-2026-02-07` **只取读数** —— 该工具链与 wrapper
# 内建 rustc 逐字相同 (1.95.0-nightly 2026-02-06) 且已装 rustc-dev/rust-src, 是唯一能加载
# wrapper 的已装工具链; 仓库工具链仍钉 nightly-2026-10-02, 编译正确性判据不受影响. 该绑定属
# 「审计口径」决策 (非仓库工具链跑门禁), 故注释到此为止, 读数只作粗筛, 不替代仓库工具链验证.
# H-1 落地时的四点实测 (改这几处参数前先复跑, 否则腿会静默退化成假绿):
#   ① 本树在 2026-02-07 下**原样编不过**: 4 处 E0658 (result_option_map_or_default /
#      uint_bit_width / atomic_try_update ×2), 均为 2026-10 才稳定的 std API. ⇒ 用
#      `-Zcrate-attr=feature(...)` 注入特性门 (不改源码); 注意 RUSTFLAGS 会**覆盖**
#      src/rust/.cargo/config.toml 的 target rustflags, 故 `-C relocation-model=static
#      -C link-arg=-nostdlib` 必须在本变量里重述.
#   ② 该工具链编译 sha2 0.11 在 **debug** 档触发 `rustc-LLVM ERROR: Do not know how to split
#      the result of this operator!` (P-56 记录的同一个), release 档通过 ⇒ 必须 `--release`.
#   ③ `-k all` 在 kernel-privileged 上让 lockbud 自身 ICE ⇒ 本腿固定 `-k deadlock` (腿的声明
#      范围就是死锁; atomicity/memory/panic 检测器不带门禁, 数据竞争静态面仍由
#      audit_deadlock_matrix.py 承担).
#   ④ P-71 拆 crate 后 `-l kernel` 只命中 glue crate (白名单是按 crate 名精确匹配,
#      kernel-privileged/functions/edgine-abi 都不在内) ⇒ 必须列全本仓 crate; 且 lockbud
#      **只在编译期分析**: 复用 target-dir 时 cargo 不重编, 还会把上次 wrapper 的 stderr
#      回放进本轮输出 —— 实测温跑 0.08s / 零 Compiling, 却仍有 4 条 `Detecting deadlock`
#      (时间戳全是上一轮的), 单看分析条数会假绿. 故专用 target-dir 每轮 rm -rf (承重),
#      并把「本轮实编 crate 数」与「分析条数」分别对 crate 数对账, 任一不足都拒绝.
step "3/6 Lockbud 死锁扫描"
pushd src/rust > /dev/null
unset RUSTC_WRAPPER
LOCKBUD_TOOLCHAIN="nightly-2026-02-07"
LOCKBUD_CRATES="kernel,kernel-privileged,kernel-functions,edgine-abi"
LOCKBUD_TARGET_DIR="$PROJECT_ROOT/other/target-lockbud"
# RUSTFLAGS 覆盖 target rustflags ⇒ 三条 -C 与特性门都写在同一处 (见上方实测①).
LOCKBUD_RUSTFLAGS='-C relocation-model=static -C link-arg=-nostdlib -Zcrate-attr=feature(result_option_map_or_default,uint_bit_width,atomic_try_update)'
IFS=',' read -r -a LOCKBUD_CRATE_ARR <<< "$LOCKBUD_CRATES"
LOCKBUD_EXPECTED=${#LOCKBUD_CRATE_ARR[@]}
if ! command -v cargo-lockbud >/dev/null 2>&1 || ! command -v lockbud >/dev/null 2>&1; then
    skip_leg "lockbud" "工具缺失: lockbud / cargo-lockbud 不在 PATH (两者由同一次 cargo install 产出, 安装步骤见 scripts/requirements.sh)"
elif ! rustup toolchain list 2>/dev/null | grep -q "^${LOCKBUD_TOOLCHAIN}-"; then
    skip_leg "lockbud" "取证工具链未安装: ${LOCKBUD_TOOLCHAIN} (wrapper 内建 rustc 1.95.0-nightly 2026-02-06, 只有同版本工具链能加载; 安装: rustup toolchain install ${LOCKBUD_TOOLCHAIN} --component rust-src,rustc-dev)"
elif ! rustup component list --installed --toolchain "$LOCKBUD_TOOLCHAIN" 2>/dev/null | grep -q '^rust-src'; then
    skip_leg "lockbud" "取证工具链缺 rust-src: build-std 无法编标准库 (rustup component add rust-src --toolchain ${LOCKBUD_TOOLCHAIN})"
elif ! LOCKBUD_RUSTC="$(timeout 5 rustup run "$LOCKBUD_TOOLCHAIN" lockbud --version 2>&1)"; then
    skip_leg "lockbud" "工具与取证工具链不匹配: lockbud 内建 rustc 无法在 ${LOCKBUD_TOOLCHAIN} 下加载 (上游要求同版本 nightly; 实测内建 1.95.0-nightly 2026-02-06)"
else
    # 冷缓存承重: 复用旧产物时 cargo 会回放上一轮 wrapper 日志 (见上方实测④), 每轮必须重建.
    rm -rf "$LOCKBUD_TARGET_DIR"
    LOCKBUD_OUT=$(RUSTFLAGS="$LOCKBUD_RUSTFLAGS" LOCKBUD_LOG=debug \
        cargo +"$LOCKBUD_TOOLCHAIN" lockbud -k deadlock --exit-code-on-bug -l "$LOCKBUD_CRATES" -- \
        --release --manifest-path ../kernel/Cargo.toml --target x86_64-unknown-none \
        --target-dir "$LOCKBUD_TARGET_DIR" "${BUILD_STD_CFG[@]}" 2>&1) && LOCKBUD_RC=0 || LOCKBUD_RC=$?
    LOCKBUD_ANALYZED=$(printf '%s\n' "$LOCKBUD_OUT" | grep -c "Detecting deadlock" || true)
    LOCKBUD_BUILT=$(printf '%s\n' "$LOCKBUD_OUT" | grep -cE '^   Compiling (kernel|kernel-privileged|kernel-functions|edgine-abi) v' || true)
    if [ "$LOCKBUD_RC" -ne 0 ]; then
        printf '%s\n' "$LOCKBUD_OUT" | grep -vE '^\[[0-9T:.-]+Z DEBUG lockbud' | tail -30
        err "lockbud: 扫描返回非零 (exit=${LOCKBUD_RC}, 已分析 ${LOCKBUD_ANALYZED}/${LOCKBUD_EXPECTED} crate) —— --exit-code-on-bug 下非零即发现问题, 按 §2.2「强制」阻断 (P-47 甲 / P-56 ③)"
    elif [ "$LOCKBUD_ANALYZED" -lt "$LOCKBUD_EXPECTED" ] || [ "$LOCKBUD_BUILT" -lt "$LOCKBUD_EXPECTED" ]; then
        printf '%s\n' "$LOCKBUD_OUT" | grep -vE '^\[[0-9T:.-]+Z DEBUG lockbud' | tail -30
        err "lockbud: 扫描读数不可信 (分析 ${LOCKBUD_ANALYZED}/${LOCKBUD_EXPECTED}, 本轮实编 ${LOCKBUD_BUILT}/${LOCKBUD_EXPECTED} crate) —— 白名单失配则分析不到, 复用旧产物则由 cargo 回放假读数; 两种都不算扫描发生 (不接受假绿)"
    else
        ok "lockbud: 扫描通过 (实编并分析 ${LOCKBUD_ANALYZED}/${LOCKBUD_EXPECTED} crate, 零发现; wrapper 内建 ${LOCKBUD_RUSTC})"
    fi
fi
popd > /dev/null

# ── 已退役: miri (2026-06-26 弃用) ──
# 原 Miri 严格 provenance 配置验证已删除, UB 检测由 Rust 编译期 + 7 个审计脚本覆盖

# ── 4. QEMU 真实启动测试 (full 模式) ──────────────────────────
# 双架构内核必须在 QEMU 中真实启动通过
# 跳过条件: QEMU 二进制不可用 ⇒ skip_leg 记账 (P-55 乙: 日志点名「本腿未执行」，退出码不变)
# 取证腿: 三个子腿的全量输出分别落 other/build/log/audit_*.log, 终端只留尾部;
# 偶发红归因需要完整判定链, 只靠 tail 会把证据丢掉 (失败信息点名日志路径).
step "4/6 QEMU 双架构真实启动测试"
if [ "$MODE" = "full" ]; then
    if command -v qemu-system-x86_64 >/dev/null 2>&1 && command -v qemu-system-aarch64 >/dev/null 2>&1; then
        # G6 丙: full 档全部 QEMU 腿都要带 init 探针标记 (/opt/edgine-test/share/selftest). 统一在此
        # export, 覆盖各腿内部的 `make ARCH=... all` 与 feature 腿跑完后的"复原
        # 默认构建" —— 任一条腿漏带都会让后续腿读到无标记载荷, 断言集体变红.
        # 出货构建不经过本分支, 故默认打包仍不带标记; 负向判据由
        # scripts/kernel_selftest_test.sh 显式 SELFTEST_PAYLOAD=0 承担.
        export SELFTEST_PAYLOAD=1
        # B01-16 修复: 设置 FAIL_OK=0 让 QEMU 测试失败立即阻断.
        # 原脚本默认 FAIL_OK=1, 启动失败时仍返 0 (虚假通过).
        # 捕获式退出码 (B01-25 惯用法, P-55 ②): `if cmd | tail` 在 pipefail 下失败即走
        # else, 「失败 (exit=…)」分支不可达、真因被「执行异常」吞掉.
        # 取证腿: 终端只留尾部若干行, 全量输出落盘并在失败信息中点名 —— 偶发红
        # 归因需要完整判定链 (哪条判据、哪一行里程碑缺失), 只靠 tail 会把证据丢掉.
        EVIDENCE_DIR="$PROJECT_ROOT/other/build/log"
        mkdir -p "$EVIDENCE_DIR"
        QEMU_EVIDENCE="$EVIDENCE_DIR/audit_qemu_boot_all.log"
        set +e
        QEMU_OUT=$(FAIL_OK=0 "$PROJECT_ROOT/scripts/qemu_boot_test.sh" all 2>&1)
        QEMU_RC=$?
        set -e
        printf '%s\n' "$QEMU_OUT" > "$QEMU_EVIDENCE"
        printf '%s\n' "$QEMU_OUT" | tail -6
        printf '   全量输出: %s\n' "$QEMU_EVIDENCE"
        if [ "$QEMU_RC" -eq 0 ]; then
            ok "QEMU 双架构启动测试: 2/2 通过"
        else
            err "QEMU 双架构启动测试失败 (exit=$QEMU_RC, 全量输出见 $QEMU_EVIDENCE)"
        fi

        # P1 VT 腿: 键盘 Ctrl+Alt+F2/F1 覆盖「IDT IRQ1 + IOAPIC 路由 + 扫描码 +
        # softirq + 懒分配 VT2」整链; 同一 VM 内再跑真实用户态探针:
        # init 把 devfs 挂到 /dev, open /dev/tty 绑定 VT2 → VT_ACTIVATE(1) →
        # close 回收 → 再 VT_ACTIVATE(2) 得 ENXIO。单靠 qemu_boot_test 的启动
        # 里程碑无法发现键盘 IRQ 未接线, 也无法证明 tty 引用计数/回收真的发生.
        VT_EVIDENCE="$EVIDENCE_DIR/audit_qemu_vt.log"
        set +e
        VT_OUT=$("$PROJECT_ROOT/scripts/qemu_vt_test.sh" 2>&1)
        VT_RC=$?
        set -e
        printf '%s\n' "$VT_OUT" > "$VT_EVIDENCE"
        printf '%s\n' "$VT_OUT" | tail -6
        printf '   全量输出: %s\n' "$VT_EVIDENCE"
        if [ "$VT_RC" -eq 0 ]; then
            ok "QEMU VT 键盘切换 + 生产 /dev 挂载 + 真实用户态 /dev/tty/ioctl 通过 (P1)"
        else
            err "QEMU VT 键盘/用户态 tty 切换失败 (exit=$VT_RC, 全量输出见 $VT_EVIDENCE)"
        fi

        # GFX-1 evdev 输入腿: 真 QEMU 中验证 /dev/input/event0/1 的 ioctl 子集、
        # 阻塞 read 唤醒、VT 热键消费 (不进 evdev) 以及 PS/2 键盘/鼠标完整事件链.
        INPUT_EVIDENCE="$EVIDENCE_DIR/audit_qemu_input.log"
        set +e
        INPUT_OUT=$("$PROJECT_ROOT/scripts/qemu_input_test.sh" 2>&1)
        INPUT_RC=$?
        set -e
        printf '%s\n' "$INPUT_OUT" > "$INPUT_EVIDENCE"
        printf '%s\n' "$INPUT_OUT" | tail -5
        printf '   全量输出: %s\n' "$INPUT_EVIDENCE"
        if [ "$INPUT_RC" -eq 0 ]; then
            ok "QEMU evdev 输入全链路通过 (GFX-1: ioctl/read/poll/热键/键盘/鼠标)"
        else
            err "QEMU evdev 输入全链路失败 (exit=$INPUT_RC, 全量输出见 $INPUT_EVIDENCE)"
        fi

        # GFX-1 aarch64 输入腿: QEMU virt + virtio-keyboard-device, 验证 virtio-input
        # 探测/特性协商/eventq 预填/GIC SPI 中断与用户态 /dev/input/event0 全链路.
        INPUT_A64_EVIDENCE="$EVIDENCE_DIR/audit_qemu_input_aarch64.log"
        set +e
        INPUT_A64_OUT=$("$PROJECT_ROOT/scripts/qemu_input_a64_test.sh" 2>&1)
        INPUT_A64_RC=$?
        set -e
        printf '%s\n' "$INPUT_A64_OUT" > "$INPUT_A64_EVIDENCE"
        printf '%s\n' "$INPUT_A64_OUT" | tail -5
        printf '   全量输出: %s\n' "$INPUT_A64_EVIDENCE"
        if [ "$INPUT_A64_RC" -eq 0 ]; then
            ok "QEMU aarch64 virtio-input 键盘全链路通过 (GFX-1)"
        else
            err "QEMU aarch64 virtio-input 键盘全链路失败 (exit=$INPUT_A64_RC, 全量输出见 $INPUT_A64_EVIDENCE)"
        fi

        # GFX-2 x86_64 DRM/KMS legacy 腿: /dev/dri/card0 所有/缓冲/呈现全链路,
        # QEMU monitor screendump 校验 SETCRTC 红块 -> PAGE_FLIP 绿块.
        DRM_EVIDENCE="$EVIDENCE_DIR/audit_qemu_drm_x86_64.log"
        set +e
        DRM_OUT=$("$PROJECT_ROOT/scripts/qemu_drm_test.sh" 2>&1)
        DRM_RC=$?
        set -e
        printf '%s\n' "$DRM_OUT" > "$DRM_EVIDENCE"
        printf '%s\n' "$DRM_OUT" | tail -6
        printf '   全量输出: %s\n' "$DRM_EVIDENCE"
        if [ "$DRM_RC" -eq 0 ]; then
            ok "QEMU x86_64 simpledrm DRM 全链路通过 (GFX-2: ioctl/master/dumb/setcrtc/flip/event/screendump/cleanup)"
        else
            err "QEMU x86_64 simpledrm DRM 全链路失败 (exit=$DRM_RC, 全量输出见 $DRM_EVIDENCE)"
        fi

        # GFX-2 aarch64 DRM/KMS legacy 腿: DTB 注入 simple-framebuffer,
        # QEMU monitor pmemsave 读显存首像素验证红->绿块切换.
        DRM_A64_EVIDENCE="$EVIDENCE_DIR/audit_qemu_drm_aarch64.log"
        set +e
        DRM_A64_OUT=$("$PROJECT_ROOT/scripts/qemu_drm_a64_test.sh" 2>&1)
        DRM_A64_RC=$?
        set -e
        printf '%s\n' "$DRM_A64_OUT" > "$DRM_A64_EVIDENCE"
        printf '%s\n' "$DRM_A64_OUT" | tail -6
        printf '   全量输出: %s\n' "$DRM_A64_EVIDENCE"
        if [ "$DRM_A64_RC" -eq 0 ]; then
            ok "QEMU aarch64 simpledrm DRM 全链路通过 (GFX-2: ioctl/master/dumb/setcrtc/flip/event/pmemsave/cleanup)"
        else
            err "QEMU aarch64 simpledrm DRM 全链路失败 (exit=$DRM_A64_RC, 全量输出见 $DRM_A64_EVIDENCE)"
        fi

        # GFX-4 共享缓冲腿: 双架构 QEMU 中验证 Unix socket SCM_RIGHTS 跨进程
        # 传 memfd、ftruncate 精确长度、mmap(MAP_SHARED) 双向可见与 fd 生命周期.
        GFX4_EVIDENCE="$EVIDENCE_DIR/audit_qemu_gfx_shm.log"
        set +e
        GFX4_OUT=$("$PROJECT_ROOT/scripts/qemu_gfx_shm_test.sh" all 2>&1)
        GFX4_RC=$?
        set -e
        printf '%s\n' "$GFX4_OUT" > "$GFX4_EVIDENCE"
        printf '%s\n' "$GFX4_OUT" | tail -6
        printf '   全量输出: %s\n' "$GFX4_EVIDENCE"
        if [ "$GFX4_RC" -eq 0 ]; then
            ok "QEMU 双架构 GFX-4 SCM_RIGHTS + memfd 共享缓冲全链路通过"
        else
            err "QEMU 双架构 GFX-4 共享缓冲链路失败 (exit=$GFX4_RC, 全量输出见 $GFX4_EVIDENCE)"
        fi

        # GFX-5 UAPI 探针腿: 双架构 QEMU 跑 /opt/edgine-test/bin/gfx-probe,
        # 覆盖 x86 Bochs normal / x86 cirrus simpledrm / x86 Bochs+gfx-panic-probe
        # 受控 panic 抢占 / aarch64 DTB simpledrm+virtio 键鼠四条子腿; 探针通过
        # userlib::sys::drm 薄封装走 VERSION/CAP/RESOURCES/MODE/MASTER/DUMB/ADDFB/
        # SETCRTC/PAGE_FLIP/VBLANK/INPUT/VT/owner-kill 全链路.
        GFX5_EVIDENCE="$EVIDENCE_DIR/audit_qemu_gfx_probe.log"
        set +e
        GFX5_OUT=$("$PROJECT_ROOT/scripts/qemu_gfx_probe_test.sh" all 2>&1)
        GFX5_RC=$?
        set -e
        printf '%s\n' "$GFX5_OUT" > "$GFX5_EVIDENCE"
        printf '%s\n' "$GFX5_OUT" | tail -8
        printf '   全量输出: %s\n' "$GFX5_EVIDENCE"
        if [ "$GFX5_RC" -eq 0 ]; then
            ok "QEMU 双架构 GFX-5 DRM UAPI 探针、输入/VT/owner-kill/panic 抢占全链路通过"
        else
            err "QEMU 双架构 GFX-5 UAPI 探针链路失败 (exit=$GFX5_RC, 全量输出见 $GFX5_EVIDENCE)"
        fi

        # BPF-7 探针腿: 双架构 QEMU 跑 init-test 内置 BPF 全链路探针
        # (map 创建/更新/查询、失败 verifier 日志、带日志成功加载、OBJ_GET_INFO、
        # PROG_TEST_RUN 执行、关闭 fd 后 -EBADF 与资源回收).
        BPF7_EVIDENCE="$EVIDENCE_DIR/audit_qemu_bpf_probe.log"
        set +e
        BPF7_OUT=$("$PROJECT_ROOT/scripts/qemu_bpf_probe_test.sh" all 2>&1)
        BPF7_RC=$?
        set -e
        printf '%s\n' "$BPF7_OUT" > "$BPF7_EVIDENCE"
        printf '%s\n' "$BPF7_OUT" | tail -6
        printf '   全量输出: %s\n' "$BPF7_EVIDENCE"
        if [ "$BPF7_RC" -eq 0 ]; then
            ok "QEMU 双架构 BPF-7 verifier log + 创建/加载/执行/关闭回收全链路通过"
        else
            err "QEMU 双架构 BPF-7 全链路探针失败 (exit=$BPF7_RC, 全量输出见 $BPF7_EVIDENCE)"
        fi

        # K-07a: 线程组判据的固定轮次压力 (专项脚本 scripts/thread_stress_test.sh).
        # 多线程缺陷 (丢唤醒 / join 竞态 / 跨核时序) 天然偶发, 单次启动不足以判稳;
        # full 档固定每架构 N 轮 (默认 3, THREAD_STRESS_ROUNDS 可上调). 与上一子腿
        # 分工: qemu_boot_test 证「单次能过」, 本子腿证「重复能过」. 镜像由上一子腿
        # 的 make ARCH=<arch> all 产出, 故必须排在其后.
        STRESS_ROUNDS="${THREAD_STRESS_ROUNDS:-3}"
        STRESS_EVIDENCE="$EVIDENCE_DIR/audit_thread_stress.log"
        set +e
        STRESS_OUT=$(THREAD_STRESS_ARCH=both "$PROJECT_ROOT/scripts/thread_stress_test.sh" "$STRESS_ROUNDS" 2>&1)
        STRESS_RC=$?
        set -e
        printf '%s\n' "$STRESS_OUT" > "$STRESS_EVIDENCE"
        printf '%s\n' "$STRESS_OUT" | tail -3
        printf '   全量输出: %s\n' "$STRESS_EVIDENCE"
        if [ "$STRESS_RC" -eq 0 ]; then
            ok "线程组多轮压力: ${STRESS_ROUNDS} 轮 x 2 架构全通过 (K-07a)"
        else
            err "线程组多轮压力失败 (exit=$STRESS_RC, 全量输出见 $STRESS_EVIDENCE)"
        fi

        # K-07b: initramfs 载体腿 (scripts/initramfs_boot_test.sh).
        # D4 严格零嵌入后内嵌 init.bin 路径已删除, 载体链 (boot-module cpio → ramfs →
        # VFS 读 /init → ELF 装载) 就是**出货启动形态**; D4-e 起 `initramfs` feature
        # 退役 (解包无条件执行), 本腿构建默认镜像 (lockdep 常开), 不切 KERNEL_FEATURES.
        # 仍单列一腿: 它断言载体链五条里程碑 (解包条目数 / rdinit 选中的 init-test /
        # THREAD / EXEC / SCHED 守恒), 比默认启动腿的判据更细.
        # 依赖 python3 (verify_image_arch.py), 与上一子腿同样已在 QEMU 可用分支内.
        CPIO_EVIDENCE="$EVIDENCE_DIR/audit_initramfs_boot.log"
        set +e
        CPIO_OUT=$("$PROJECT_ROOT/scripts/initramfs_boot_test.sh" all 2>&1)
        CPIO_RC=$?
        set -e
        printf '%s\n' "$CPIO_OUT" > "$CPIO_EVIDENCE"
        printf '%s\n' "$CPIO_OUT" | tail -8
        printf '   全量输出: %s\n' "$CPIO_EVIDENCE"
        if [ "$CPIO_RC" -eq 0 ]; then
            ok "initramfs 载体双架构启动: PID 1 由 rdinit 选中的 init-test 加载并通过 (K-07b 批1)"
        else
            err "initramfs 载体启动失败 (exit=$CPIO_RC, 全量输出见 $CPIO_EVIDENCE)"
        fi

        # mm-lifecycle M4 / WASM P1: 用户态 wasmi stdio + mmap 用户 VA 断言
        # (专项脚本 scripts/wasmi_boot_test.sh, 双架构真构建真启动).
        # 判据: hello from wasmi + [WASMI] exit=0 + [WASMI] mmap >= [MM] user_va_lower_bound
        # 且 >= [MM] user_mmap_lower_bound (后者把旧裸页回退的物理地址段排除在外).
        # 脚本自行切换 KERNEL_FEATURES=wasm_userspace 并在判定后复原默认构建;
        # 排在此处先于 lockdep feature 腿, 避免两腿的 feature 产物互相污染.
        WASMI_EVIDENCE="$EVIDENCE_DIR/audit_wasmi_boot.log"
        set +e
        WASMI_OUT=$(WASMI_BOOT_TIMEOUT=90 "$PROJECT_ROOT/scripts/wasmi_boot_test.sh" all 2>&1)
        WASMI_RC=$?
        set -e
        printf '%s\n' "$WASMI_OUT" > "$WASMI_EVIDENCE"
        printf '%s\n' "$WASMI_OUT" | tail -6
        printf '   全量输出: %s\n' "$WASMI_EVIDENCE"
        if [ "$WASMI_RC" -eq 0 ]; then
            ok "wasmi 用户态 stdio + mmap 用户 VA 断言: 双架构通过 (mm M4 / WASM P1)"
        else
            err "wasmi 用户态 stdio 腿失败 (exit=$WASMI_RC, 全量输出见 $WASMI_EVIDENCE)"
        fi

        # WASM P3: 专项 WASI 覆盖探针 (scripts/wasmi_wasi_test.sh, 双架构真构建真启动).
        # 判据: P3 start + P3 done fails=0 (36 项逐函数断言) + [WASMI-P3] exit=0.
        # 与上一腿同为 KERNEL_FEATURES=wasm_userspace; 脚本各自判定后复原默认构建.
        WASI_P3_EVIDENCE="$EVIDENCE_DIR/audit_wasmi_wasi_p3.log"
        set +e
        WASI_P3_OUT=$(WASMI_WASI_TIMEOUT=90 "$PROJECT_ROOT/scripts/wasmi_wasi_test.sh" all 2>&1)
        WASI_P3_RC=$?
        set -e
        printf '%s\n' "$WASI_P3_OUT" > "$WASI_P3_EVIDENCE"
        printf '%s\n' "$WASI_P3_OUT" | tail -6
        printf '   全量输出: %s\n' "$WASI_P3_EVIDENCE"
        if [ "$WASI_P3_RC" -eq 0 ]; then
            ok "wasmi WASI 覆盖探针: 双架构 36 项断言全通过 (WASM P3)"
        else
            err "wasmi WASI 覆盖探针失败 (exit=$WASI_P3_RC, 全量输出见 $WASI_P3_EVIDENCE)"
        fi

        # #125 (P-62 甲 第五项 feature 腿): lockdep 构建面探针 (scripts/lockdep_feature_probe.sh).
        # lockdep 不在启动日志 capabilities 行里 (该行只有 smp/preempt/kaslr/kpti/freg),
        # 起一趟证不了它真编进了镜像, 故判据取构建面字符串两侧: lockdep 构建与默认构建
        # 各含 "circular dependency" 恰 1 段. A-1 (2026-11-08 裁定甲「全量常开」) 起
        # lockdep 在默认 features 里 ⇒ 默认侧期望由 0 重指为 1 (同批裁定的附带后果):
        # 正向钉「显式 feature 请求不丢不重」, 默认侧钉「常开真落地」. A-1 之前的反向
        # 判据「该串由 feature 门控」随常开退役 —— 出货面已无默认关闭构建, 该性质只能
        # 在 `--no-default-features` 上观测, 不在本腿射程内 (边界见 §8.1 A-1 行).
        # 排在本步骤最后: 本腿同样切 KERNEL_FEATURES (双架构各一次 feature 构建 + 一次
        # 默认重建), 跑完自行复原默认镜像, 不把 feature 产物留给后续腿.
        LOCKDEP_EVIDENCE="$EVIDENCE_DIR/audit_lockdep_probe.log"
        set +e
        LOCKDEP_OUT=$("$PROJECT_ROOT/scripts/lockdep_feature_probe.sh" all 2>&1)
        LOCKDEP_RC=$?
        set -e
        printf '%s\n' "$LOCKDEP_OUT" > "$LOCKDEP_EVIDENCE"
        printf '%s\n' "$LOCKDEP_OUT" | tail -6
        printf '   全量输出: %s\n' "$LOCKDEP_EVIDENCE"
        if [ "$LOCKDEP_RC" -eq 0 ]; then
            ok "lockdep 构建面探针: 双架构正向/默认两侧符合 (P-62 #125)"
        else
            err "lockdep 构建面探针失败 (exit=$LOCKDEP_RC, 全量输出见 $LOCKDEP_EVIDENCE)"
        fi

        # kernel-selftest G5 (D2 裁甲): 启动期自测闸门双侧腿 (scripts/kernel_selftest_test.sh).
        # 判据两侧: 默认构建 strings 无自检页眉串、启动日志无 `[DISPLAY] self-test` 与
        # `[SMP] TLB probe`（且必须见 `Edgine initialized`, 防「没启动所以没自检行」假绿）;
        # 自测构建 strings 页眉串 >=1、`-smp 2` 下 `[DISPLAY] self-test: ALL PASSED` 与
        # `[SMP] TLB probe PASS` 同现. 分工: host 侧形状锁只钉 cfg 形态, 本腿证 feature
        # 转发链真编进镜像且探针真跑. 排在 feature 腿之后: 脚本自带默认/自测两次构建,
        # 退出时复原默认镜像, 不把 feature 产物留给后续腿.
        SELFTEST_EVIDENCE="$EVIDENCE_DIR/audit_kernel_selftest.log"
        set +e
        SELFTEST_OUT=$("$PROJECT_ROOT/scripts/kernel_selftest_test.sh" 2>&1)
        SELFTEST_RC=$?
        set -e
        printf '%s\n' "$SELFTEST_OUT" > "$SELFTEST_EVIDENCE"
        printf '%s\n' "$SELFTEST_OUT" | tail -6
        printf '   全量输出: %s\n' "$SELFTEST_EVIDENCE"
        if [ "$SELFTEST_RC" -eq 0 ]; then
            ok "内核启动期自测闸门: 默认面零痕迹 / 自测面探针真跑 (kernel-selftest G5)"
        else
            err "内核启动期自测闸门失败 (exit=$SELFTEST_RC, 全量输出见 $SELFTEST_EVIDENCE)"
        fi

        # #108 丙: aarch64 缺页 / COW 恢复路径真跑腿 (专项脚本 scripts/aarch64_cow_boot_test.sh).
        # 用户 2026-11-07 裁定 丙 —— 新增独立脚本腿接入 full 档步骤 4, **不改** qemu_boot_test.sh
        # 的任何既有判据. 分工: host 侧形状锁 (aarch64_cow_fault_wiring_test.rs) 只钉源码形态,
        # 位极性 / 表根 / 重试链 / 射程四类写反都能编译且 host 全绿; 本腿证机器码语义真在跑.
        # 判据四条: `[COW] PASS` 三腿全过 + 无 `[COW] FAIL` + EC=0x25 同 EL 数据异常硬零
        # (核态 uaccess 破 COW 支路) + EC=0x24 读数 >=1 且 KPTI 收割行在 (反向: 射程未放宽).
        # 排在 feature 腿之后: 前面的 feature 腿已把镜像复原成默认构建, 本腿自带构建与自检.
        COW_EVIDENCE="$EVIDENCE_DIR/audit_aarch64_cow_boot.log"
        set +e
        COW_OUT=$("$PROJECT_ROOT/scripts/aarch64_cow_boot_test.sh" 2>&1)
        COW_RC=$?
        set -e
        printf '%s\n' "$COW_OUT" > "$COW_EVIDENCE"
        printf '%s\n' "$COW_OUT" | tail -6
        printf '   全量输出: %s\n' "$COW_EVIDENCE"
        if [ "$COW_RC" -eq 0 ]; then
            ok "aarch64 缺页/COW 恢复路径真跑腿: 四判据全符合 (#108 丙)"
        else
            err "aarch64 缺页/COW 真跑腿失败 (exit=$COW_RC, 全量输出见 $COW_EVIDENCE)"
        fi

        # D4-i 丙: UEFI(OVMF) 引导真跑腿 (专项脚本 scripts/uefi_boot_test.sh).
        # 既有启动腿全经 SeaBIOS, 而 D4-g/D4-i 修的三处缺陷 (MB2 信息块指针硬编码 0 /
        # tag4 覆盖 tag6 内存图 / inline RSDP 被当指针读) **只在 UEFI 下暴露** ——
        # BIOS 腿全绿证不了它们, 故单列本腿. 判据 = ACPI 经 MB2 + 三表 + 双核上线 +
        # firmware 预留声明/登记两侧对账 + 内存图权威 + 载体链 + 用户态探针可达面.
        # `[THREAD]` 腿按用户裁定「登记独立工程 + 腿按可达面接线」**显式不判**:
        # 预存缺陷已登记 docs/plan/uefi-thread-exit-hang.md, 脚本无条件打印横幅点名该册
        # (非静默跳过 —— 静默跳过在 full 档读起来和通过一样).
        # OVMF 发现单源在脚本的 `--probe`: 门禁侧不另抄候选路径清单 (两份必漂移);
        # 固件缺失走 skip_leg 三态 (零读数, 不当绿).
        # 排在 aarch64 COW 腿之后: 本腿构建 x86_64 出货默认镜像, 不切 feature, 无需尾部复原.
        UEFI_EVIDENCE="$EVIDENCE_DIR/audit_uefi_boot.log"
        set +e
        UEFI_PROBE=$("$PROJECT_ROOT/scripts/uefi_boot_test.sh" --probe 2>&1)
        UEFI_PROBE_RC=$?
        set -e
        if [ "$UEFI_PROBE_RC" -eq 0 ]; then
            set +e
            UEFI_OUT=$("$PROJECT_ROOT/scripts/uefi_boot_test.sh" x86_64 2>&1)
            UEFI_RC=$?
            set -e
            printf '%s\n' "$UEFI_OUT" > "$UEFI_EVIDENCE"
            printf '%s\n' "$UEFI_OUT" | tail -8
            printf '   全量输出: %s\n' "$UEFI_EVIDENCE"
            if [ "$UEFI_RC" -eq 0 ]; then
                ok "UEFI(OVMF) 引导真跑腿: 可达面判据全符合 (D4-i 丙; [THREAD] 显式不判)"
            else
                err "UEFI 引导真跑腿失败 (exit=$UEFI_RC, 全量输出见 $UEFI_EVIDENCE)"
            fi
        else
            printf '%s\n' "$UEFI_PROBE" > "$UEFI_EVIDENCE"
            skip_leg "uefi" "$UEFI_PROBE"
        fi

        # UB: 原生 UEFI 引导腿 (scripts/uefi_native_test.sh) — EFI stub + UKI 直接
        # 启动, 以 GPT + FAT32 ESP 磁盘镜像在 OVMF/AAVMF 上分别真跑 x86_64 与
        # aarch64. 与上面旧 GRUB2 Multiboot2 ISO 腿互补: 旧腿证过渡期兼容路径,
        # 本腿证不依赖 GRUB 的 UKI/BLS 标准启动链. 固件缺失走 skip_leg 三态.
        UEFI_NATIVE_EVIDENCE="$EVIDENCE_DIR/audit_uefi_native_boot.log"
        set +e
        UEFI_NATIVE_PROBE=$("$PROJECT_ROOT/scripts/uefi_native_test.sh" --probe 2>&1)
        UEFI_NATIVE_PROBE_RC=$?
        set -e
        if [ "$UEFI_NATIVE_PROBE_RC" -eq 0 ]; then
            set +e
            UEFI_NATIVE_OUT=$(UEFI_NATIVE_TIMEOUT=360 "$PROJECT_ROOT/scripts/uefi_native_test.sh" all 2>&1)
            UEFI_NATIVE_RC=$?
            set -e
            printf '%s\n' "$UEFI_NATIVE_OUT" > "$UEFI_NATIVE_EVIDENCE"
            printf '%s\n' "$UEFI_NATIVE_OUT" | tail -8
            printf '   全量输出: %s\n' "$UEFI_NATIVE_EVIDENCE"
            if [ "$UEFI_NATIVE_RC" -eq 0 ]; then
                ok "原生 UEFI 引导真跑腿: EFI stub + UKI/ESP 双架构通过 (UB)"
            else
                err "原生 UEFI 引导真跑腿失败 (exit=$UEFI_NATIVE_RC, 全量输出见 $UEFI_NATIVE_EVIDENCE)"
            fi
        else
            printf '%s\n' "$UEFI_NATIVE_PROBE" > "$UEFI_NATIVE_EVIDENCE"
            skip_leg "uefi_native" "$UEFI_NATIVE_PROBE"
        fi

        # P1 空盘不写盘救援 + 生产 /dev 腿 (x86_64): scripts/x86_64_ahci_qd_boot_test.sh devmnt.
        # 内核 boot 已把空盘格式化/安装移出临界路径: 空盘只报 No valid uberblock、
        # 保持盘内容不变并回落 ramfs 救援环境. 本腿用出货默认镜像 (不切诊断 feature)
        # 跑空盘首启 + 同盘二启, 判据:
        # 两启磁盘未变 (SHA-256) + disks untouched + memory mode (no valid installed root)
        # + ramfs 挂载 + [MSYNC]/[DEVMNT]/[PROCFS] PASS; 格式化/安装/直根挂载行与 panic / FAIL 硬零.
        # 已安装 EGFS 盘直根启动由用户态安装器产出的镜像单独验证; 诊断腿(ncq/wake/bench)
        # 需通过 AHCI_QD_INSTALLED_IMG 提供该已安装盘.
        # 脚本自带 devmnt 模式 (看到判据行即结束 QEMU), 单次约 10s.
        X86_DEVMNT_EVIDENCE="$EVIDENCE_DIR/audit_x86_64_disk_devmnt.log"
        set +e
        X86_DEVMNT_OUT=$("$PROJECT_ROOT/scripts/x86_64_ahci_qd_boot_test.sh" devmnt 2>&1)
        X86_DEVMNT_RC=$?
        set -e
        printf '%s\n' "$X86_DEVMNT_OUT" > "$X86_DEVMNT_EVIDENCE"
        printf '%s\n' "$X86_DEVMNT_OUT" | tail -6
        printf '   全量输出: %s\n' "$X86_DEVMNT_EVIDENCE"
        if [ "$X86_DEVMNT_RC" -eq 0 ]; then
            ok "x86_64 空盘不写盘救援 + 生产 /dev 挂载真跑腿: 两启判据全符合 (P1)"
        else
            err "x86_64 空盘不写盘救援 + 生产 /dev 挂载真跑腿失败 (exit=$X86_DEVMNT_RC, 全量输出见 $X86_DEVMNT_EVIDENCE)"
        fi

        # D5-b: aarch64 EGFS 空盘边界真跑腿 (专项脚本 scripts/aarch64_egfs_disk_boot_test.sh).
        # 内核 boot 不再对空盘格式化/安装: 有盘但无有效 uberblock 时只打印 disks untouched
        # 并以 memory mode 回落 ramfs 救援/安装介质环境. 已安装 EGFS 盘直根启动需用户态
        # 安装器写出的盘镜像, 属受控环境单独验证.
        # 三相判据: 空盘首启 (注册 1 块 + 不写盘 + ramfs 挂载 + 单次解包 + MSYNC/DEVMNT/
        # PROCFS/EL0, 格式化/安装/直根挂载/超时/挂载失败硬零) + 同盘二启 (同判据且 SHA-256
        # 仍未变, 证明内核未写盘) + 无盘负控制 (memory mode + ramfs 挂载在, 直根行硬零).
        # 排在本步骤最后: 本腿构建 aarch64 出货默认镜像, 不切 feature, 无需尾部复原.
        EGFS_DISK_EVIDENCE="$EVIDENCE_DIR/audit_aarch64_egfs_disk_boot.log"
        set +e
        EGFS_DISK_OUT=$("$PROJECT_ROOT/scripts/aarch64_egfs_disk_boot_test.sh" aarch64 2>&1)
        EGFS_DISK_RC=$?
        set -e
        printf '%s\n' "$EGFS_DISK_OUT" > "$EGFS_DISK_EVIDENCE"
        printf '%s\n' "$EGFS_DISK_OUT" | tail -8
        printf '   全量输出: %s\n' "$EGFS_DISK_EVIDENCE"
        if [ "$EGFS_DISK_RC" -eq 0 ]; then
            ok "aarch64 EGFS 空盘边界真跑腿: 三相判据全符合 (D5)"
        else
            err "aarch64 EGFS 空盘边界真跑腿失败 (exit=$EGFS_DISK_RC, 全量输出见 $EGFS_DISK_EVIDENCE)"
        fi

        # 受控已安装盘直根两启腿 (双架构): 盘镜像必须由用户态安装器产出, 通过环境变量提供.
        # 未提供时记入未执行腿台账(不假绿); 提供后每架构用默认镜像连续两启, 判据:
        # EGFS mounted at / (disk) + direct boot + EGFS root present (installed root)
        # + MSYNC/DEVMNT/PROCFS; 格式化/安装/空盘回落/ramfs 挂载与 panic / FAIL 硬零.
        if [ -n "${EGFS_INSTALLED_IMG_X86_64:-}" ]; then
            X86_INSTALLED_EVIDENCE="$EVIDENCE_DIR/audit_x86_64_installed_root.log"
            set +e
            X86_INSTALLED_OUT=$(AHCI_QD_INSTALLED_IMG="$EGFS_INSTALLED_IMG_X86_64" "$PROJECT_ROOT/scripts/x86_64_ahci_qd_boot_test.sh" installed 2>&1)
            X86_INSTALLED_RC=$?
            set -e
            printf '%s\n' "$X86_INSTALLED_OUT" > "$X86_INSTALLED_EVIDENCE"
            printf '%s\n' "$X86_INSTALLED_OUT" | tail -6
            printf '   全量输出: %s\n' "$X86_INSTALLED_EVIDENCE"
            if [ "$X86_INSTALLED_RC" -eq 0 ]; then
                ok "x86_64 已安装 EGFS 直根两启: 判据全符合 (受控盘)"
            else
                err "x86_64 已安装 EGFS 直根两启失败 (exit=$X86_INSTALLED_RC, 全量输出见 $X86_INSTALLED_EVIDENCE)"
            fi
        else
            skip_leg "x86_64_egfs_installed" "未提供 EGFS_INSTALLED_IMG_X86_64 (用户态安装器产出的已安装 EGFS 盘镜像)"
        fi

        if [ -n "${EGFS_INSTALLED_IMG_AARCH64:-}" ]; then
            AARCH64_INSTALLED_EVIDENCE="$EVIDENCE_DIR/audit_aarch64_installed_root.log"
            set +e
            AARCH64_INSTALLED_OUT=$(AARCH64_EGFS_INSTALLED_IMG="$EGFS_INSTALLED_IMG_AARCH64" "$PROJECT_ROOT/scripts/aarch64_egfs_disk_boot_test.sh" aarch64 2>&1)
            AARCH64_INSTALLED_RC=$?
            set -e
            printf '%s\n' "$AARCH64_INSTALLED_OUT" > "$AARCH64_INSTALLED_EVIDENCE"
            printf '%s\n' "$AARCH64_INSTALLED_OUT" | tail -6
            printf '   全量输出: %s\n' "$AARCH64_INSTALLED_EVIDENCE"
            if [ "$AARCH64_INSTALLED_RC" -eq 0 ]; then
                ok "aarch64 已安装 EGFS 直根两启: 判据全符合 (受控盘)"
            else
                err "aarch64 已安装 EGFS 直根两启失败 (exit=$AARCH64_INSTALLED_RC, 全量输出见 $AARCH64_INSTALLED_EVIDENCE)"
            fi
        else
            skip_leg "aarch64_egfs_installed" "未提供 EGFS_INSTALLED_IMG_AARCH64 (用户态安装器产出的已安装 EGFS 盘镜像)"
        fi

        # R3: reboot 双路径真重启腿 (专项脚本 scripts/qemu_reboot_test.sh).
        # 既有启动腿一律带 `-no-reboot`, 故"重启真的发生"从未被任何门禁观测过;
        # 本腿以专用 PID 1 载荷 (src/user/reboottest) 调 reboot 后**允许 QEMU 复位**,
        # 判据 = 同一份 /init 的请求行与进用户态里程碑各出现 >=2 次 (第二轮真引导),
        # 且无 `[REBOOT] FAIL` (机制未复位而返回). x86_64 覆盖 `lidt`+`int 0` 三重
        # 故障复位, aarch64 覆盖 PSCI SYSTEM_RESET (HVC conduit + 功能号 + clobber).
        # 排在本步骤最后: 只构建默认镜像, 不切 feature, 无需尾部复原.
        REBOOT_EVIDENCE="$EVIDENCE_DIR/audit_reboot_cycle.log"
        set +e
        REBOOT_OUT=$("$PROJECT_ROOT/scripts/qemu_reboot_test.sh" all 2>&1)
        REBOOT_RC=$?
        set -e
        printf '%s\n' "$REBOOT_OUT" > "$REBOOT_EVIDENCE"
        printf '%s\n' "$REBOOT_OUT" | tail -8
        printf '   全量输出: %s\n' "$REBOOT_EVIDENCE"
        if [ "$REBOOT_RC" -eq 0 ]; then
            ok "reboot 双路径真重启腿: 双架构复位后二次引导成立 (R3)"
        else
            err "reboot 双路径真重启腿失败 (exit=$REBOOT_RC, 全量输出见 $REBOOT_EVIDENCE)"
        fi
    else
        skip_leg "qemu" "工具缺失: qemu-system-x86_64 / qemu-system-aarch64 不在 PATH (安装后本腿即执行)"
    fi
else
    echo -e "${BLUE}-> 跳过 (仅 full 模式执行; quick 模式跑 SA bootstrap 即可)${NC}"
fi

report_unexecuted_legs
report_mode_boundary
echo -e "\n${GREEN}━━━ audit (full) 完成 ━━━${NC}"
